//! Per-ArchitectureGem git-clone cache.
//!
//! Replaces "bundle every architecture gem at compiler-image build
//! time" with "clone the gem on first reference; cache by `(name, ref)`."
//! Adding a new architecture gem becomes one `ArchitectureGem` CR + a
//! git push; the operator picks it up at the next reconcile.
//!
//! See `theory/PANGEA-WORKSPACE-RECONCILIATION.md` § M8.4.
//!
//! Cache layout:
//!
//! ```text
//! /var/pangea/gems/
//!   pangea-architectures-7fb2fcc/        # name + short-ref dir
//!     .git/
//!     lib/pangea/architectures/...
//!     spec/fixtures/...
//!   pangea-architectures-main/           # also keyed by branch name
//!   pangea-cloudflare-v0.1.0/
//! ```
//!
//! Cache directories are immutable once populated; a new ref triggers
//! a fresh clone into a new directory. Old refs aren't auto-evicted —
//! disk reclamation is M8.5+ remit.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use thiserror::Error;
use tokio::process::Command;
use tracing::{info, warn};

#[derive(Debug, Error)]
pub enum GemCacheError {
    #[error("git clone failed: {0}")]
    Clone(String),
    #[error("filesystem: {0}")]
    Filesystem(String),
    #[error("invalid name (path-traversal attempt?): {0}")]
    InvalidName(String),
}

/// One cache entry. Returns paths suitable for $LOAD_PATH-prepending
/// + fixture-path-resolving.
#[derive(Debug, Clone)]
pub struct GemEntry {
    /// Where the gem tree lives on disk.
    pub gem_path: PathBuf,
    /// `gem_path/lib`. Convention: every Ruby gem ships its public
    /// API under `lib/`. Prepend this to `$LOAD_PATH` for `require`.
    pub lib_path: PathBuf,
}

#[derive(Clone)]
pub struct GemCache {
    base_dir: PathBuf,
}

impl GemCache {
    /// `base_dir` defaults to `/var/pangea/gems`. Override via
    /// `PANGEA_GEM_CACHE_DIR` for tests + dev shells where the
    /// operator can't write to the canonical path.
    pub fn from_env() -> Self {
        let base = std::env::var("PANGEA_GEM_CACHE_DIR")
            .unwrap_or_else(|_| "/var/pangea/gems".to_string());
        Self {
            base_dir: PathBuf::from(base),
        }
    }

    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Compute the cache directory for a given (name, ref). Pure —
    /// no I/O. Used by tests + by `ensure()`.
    pub fn entry_dir(&self, name: &str, git_ref: &str) -> Result<PathBuf, GemCacheError> {
        validate_name_component(name)?;
        validate_name_component(git_ref)?;
        // Truncate the ref to keep the dir name short. Full SHAs
        // collide on the prefix only at astronomically low rates,
        // but we keep enough characters to be obvious in `ls`.
        let short_ref: String = git_ref.chars().take(40).collect();
        Ok(self.base_dir.join(format!("{name}-{short_ref}")))
    }

    /// Idempotent: clone the gem if not cached, otherwise return
    /// the existing entry. `git_url` may be HTTPS or SSH; whatever
    /// the operator's git config can handle.
    pub async fn ensure(
        &self,
        name: &str,
        git_url: &str,
        git_ref: &str,
    ) -> Result<GemEntry, GemCacheError> {
        let dir = self.entry_dir(name, git_ref)?;
        let lib_path = dir.join("lib");

        if dir.is_dir() {
            // Cache hit. Check it has a .git so we know it's a real
            // clone (not a stray dir); rebuild if not.
            let has_git = dir.join(".git").exists();
            if has_git || dir.join("lib").exists() {
                // Mutable refs (branches / tags) must be refreshed to the
                // remote tip on every hit — otherwise a `main` clone is
                // frozen for the operator's whole process lifetime and new
                // commits never reconcile (the staleness bug). Immutable
                // SHA refs are final; serve them straight from cache.
                if has_git && !is_sha(git_ref) {
                    let effective_url = inject_github_token(git_url);
                    refresh_to_remote_tip(&dir, &effective_url, git_ref).await?;
                    info!(
                        name,
                        git_ref,
                        path = %dir.display(),
                        "gem cache hit (refreshed mutable ref to remote tip)"
                    );
                } else {
                    info!(name, git_ref, path = %dir.display(), "gem cache hit");
                }
                return Ok(GemEntry {
                    gem_path: dir,
                    lib_path,
                });
            }
            warn!(
                name,
                git_ref,
                path = %dir.display(),
                "stale gem cache dir without .git — re-cloning"
            );
            tokio::fs::remove_dir_all(&dir)
                .await
                .map_err(|e| GemCacheError::Filesystem(format!("remove stale {}: {e}", dir.display())))?;
        }

        // Cache miss. Make sure base_dir exists.
        tokio::fs::create_dir_all(&self.base_dir)
            .await
            .map_err(|e| {
                GemCacheError::Filesystem(format!(
                    "create base_dir {}: {e}",
                    self.base_dir.display()
                ))
            })?;

        // Apply auth token to HTTPS GitHub URLs if PANGEA_GEM_AUTH_TOKEN
        // is set in the env. Rewrites `https://github.com/...` to
        // `https://x-access-token:$TOKEN@github.com/...` so private
        // repo clones succeed. SSH URLs + non-GitHub URLs pass through.
        let effective_url = inject_github_token(git_url);

        info!(
            name,
            git_ref,
            url = git_url,  // log original (no token leak)
            path = %dir.display(),
            "cloning gem"
        );

        let output = Command::new("git")
            .arg("clone")
            .arg("--depth")
            .arg("1")
            .arg("--branch")
            .arg(git_ref)
            .arg(&effective_url)
            .arg(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| GemCacheError::Clone(format!("spawn git clone: {e}")))?;

        if !output.status.success() {
            // git clone --branch fails if `ref` is a SHA; retry without
            // --branch then `git checkout <ref>` against the default
            // branch. This is how the existing compiler image's
            // workspace clone path handles SHA refs too.
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(
                name,
                git_ref,
                stderr = %stderr,
                "shallow branch clone failed; retrying with full clone + checkout"
            );
            // Clean partial clone.
            let _ = tokio::fs::remove_dir_all(&dir).await;
            let clone = Command::new("git")
                .arg("clone")
                .arg(&effective_url)
                .arg(&dir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
                .map_err(|e| GemCacheError::Clone(format!("spawn git clone (full): {e}")))?;
            if !clone.status.success() {
                let err = String::from_utf8_lossy(&clone.stderr);
                return Err(GemCacheError::Clone(format!(
                    "full clone failed: {err}"
                )));
            }
            let checkout = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .arg("checkout")
                .arg(git_ref)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
                .map_err(|e| GemCacheError::Clone(format!("spawn git checkout: {e}")))?;
            if !checkout.status.success() {
                let err = String::from_utf8_lossy(&checkout.stderr);
                return Err(GemCacheError::Clone(format!(
                    "checkout {git_ref} failed: {err}"
                )));
            }
        }

        Ok(GemEntry {
            gem_path: dir,
            lib_path,
        })
    }
}

/// Rewrite `https://github.com/...` URLs to embed
/// `x-access-token:$PANGEA_GEM_AUTH_TOKEN@github.com/...` when the
/// env var is set. Other URL shapes (SSH, non-GitHub HTTPS) pass
/// through unchanged.
///
/// The token is the standard GitHub-Apps pattern accepted by
/// github.com — works for fine-grained PATs, classic PATs, and
/// installation tokens. Rewriting at clone time avoids needing to
/// configure git credential helpers in the container image.
fn inject_github_token(url: &str) -> String {
    let token = match std::env::var("PANGEA_GEM_AUTH_TOKEN") {
        Ok(t) if !t.is_empty() => t,
        _ => return url.to_string(),
    };
    let prefix = "https://github.com/";
    if let Some(rest) = url.strip_prefix(prefix) {
        format!("https://x-access-token:{token}@github.com/{rest}")
    } else {
        url.to_string()
    }
}

/// A git ref is immutable iff it's a commit SHA (full or abbreviated
/// hex, 7–40 chars). Branch + tag names are treated as mutable: the
/// cache re-fetches them to the remote tip on every hit so the operator
/// never serves a frozen branch clone. This is the load-bearing
/// discriminator behind the staleness fix — a `main` ref that never
/// picks up new commits is the bug; keying immutability to "looks like a
/// SHA" keeps SHA-pinned refs cheap while branches stay current.
pub(crate) fn is_sha(git_ref: &str) -> bool {
    let n = git_ref.len();
    (7..=40).contains(&n) && git_ref.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Shallow-fetch `git_ref` from `url` into an existing clone at `dir` and
/// hard-reset the working tree to it. Used on cache hits for mutable
/// refs so a long-lived clone tracks the branch tip.
async fn refresh_to_remote_tip(
    dir: &Path,
    url: &str,
    git_ref: &str,
) -> Result<(), GemCacheError> {
    let fetch = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("fetch")
        .arg("--depth")
        .arg("1")
        .arg(url)
        .arg(git_ref)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| GemCacheError::Clone(format!("spawn git fetch: {e}")))?;
    if !fetch.status.success() {
        return Err(GemCacheError::Clone(format!(
            "fetch {git_ref} failed: {}",
            String::from_utf8_lossy(&fetch.stderr)
        )));
    }
    let reset = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("reset")
        .arg("--hard")
        .arg("FETCH_HEAD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| GemCacheError::Clone(format!("spawn git reset: {e}")))?;
    if !reset.status.success() {
        return Err(GemCacheError::Clone(format!(
            "reset to FETCH_HEAD failed: {}",
            String::from_utf8_lossy(&reset.stderr)
        )));
    }
    Ok(())
}

/// Validate a name component is safe to use as a filesystem path
/// segment. Rejects path traversal, NUL, leading dots, slashes.
fn validate_name_component(s: &str) -> Result<(), GemCacheError> {
    if s.is_empty()
        || s.starts_with('.')
        || s.contains('/')
        || s.contains('\\')
        || s.contains('\0')
        || s == "."
        || s == ".."
    {
        return Err(GemCacheError::InvalidName(s.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_dir_uses_name_and_ref() {
        let cache = GemCache::new("/tmp/gems");
        let p = cache
            .entry_dir("pangea-architectures", "7fb2fcc")
            .unwrap();
        assert_eq!(p, Path::new("/tmp/gems/pangea-architectures-7fb2fcc"));
    }

    #[test]
    fn entry_dir_rejects_path_traversal() {
        let cache = GemCache::new("/tmp/gems");
        assert!(cache.entry_dir("../etc", "main").is_err());
        assert!(cache.entry_dir("ok", "../sneak").is_err());
        assert!(cache.entry_dir("a/b", "main").is_err());
        assert!(cache.entry_dir(".hidden", "main").is_err());
    }

    #[test]
    fn inject_github_token_passthrough_when_unset() {
        std::env::remove_var("PANGEA_GEM_AUTH_TOKEN");
        let url = "https://github.com/pleme-io/pangea-architectures";
        assert_eq!(inject_github_token(url), url);
    }

    #[test]
    fn inject_github_token_rewrites_when_set() {
        std::env::set_var("PANGEA_GEM_AUTH_TOKEN", "ghp_test123");
        let url = "https://github.com/pleme-io/pangea-architectures";
        let out = inject_github_token(url);
        assert_eq!(
            out,
            "https://x-access-token:ghp_test123@github.com/pleme-io/pangea-architectures"
        );
        std::env::remove_var("PANGEA_GEM_AUTH_TOKEN");
    }

    #[test]
    fn inject_github_token_passes_through_ssh_and_non_github() {
        std::env::set_var("PANGEA_GEM_AUTH_TOKEN", "ghp_test123");
        let ssh = "git@github.com:pleme-io/pangea-architectures.git";
        assert_eq!(inject_github_token(ssh), ssh, "ssh URL should pass through");
        let other = "https://gitlab.com/foo/bar";
        assert_eq!(inject_github_token(other), other, "non-github should pass through");
        std::env::remove_var("PANGEA_GEM_AUTH_TOKEN");
    }

    #[test]
    fn is_sha_distinguishes_mutable_from_immutable_refs() {
        // Immutable (SHA) — cache is final, no refresh.
        assert!(is_sha("7fb2fcc"));
        assert!(is_sha("d32fdb2f9c8f035e29620809ed7b74d0e471af5f")); // 40-hex
        assert!(is_sha("abc1234"));
        // Mutable (branch / tag names) — must refresh on every hit.
        assert!(!is_sha("main"));
        assert!(!is_sha("develop"));
        assert!(!is_sha("v0.1.0")); // contains '.' and 'v'
        assert!(!is_sha("feature/x"));
        assert!(!is_sha("release-2026"));
        // Edge: too short to be a usable abbreviated SHA.
        assert!(!is_sha("12345"));
        assert!(!is_sha(""));
        // Edge: 'deed'/'face' are hex but < 7 chars → treated as branch.
        assert!(!is_sha("dead"));
    }

    /// Proves the staleness fix: a cached clone on a mutable branch ref
    /// is refreshed to the remote tip on the next `ensure()`. Uses a
    /// local bare repo as the "remote" — no network.
    #[tokio::test]
    async fn cache_hit_refreshes_mutable_branch_to_remote_tip() {
        use std::process::Command as SyncCmd;
        let base =
            std::env::temp_dir().join(format!("gemcache-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let remote = base.join("remote.git");
        let seed = base.join("seed");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&seed).unwrap();

        let git = |args: &[&str], cwd: &Path| {
            let out = SyncCmd::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        git(&["init", "--bare", "--initial-branch=main", "."], &remote);
        git(&["init", "--initial-branch=main", "."], &seed);
        std::fs::write(seed.join("VERSION"), "v1").unwrap();
        git(&["add", "."], &seed);
        git(&["commit", "-m", "v1"], &seed);
        let remote_url = remote.to_str().unwrap();
        git(&["remote", "add", "origin", remote_url], &seed);
        git(&["push", "origin", "main"], &seed);

        let cache = GemCache::new(base.join("cache"));

        // First ensure → clones v1.
        let e1 = cache.ensure("proj", remote_url, "main").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(e1.gem_path.join("VERSION")).unwrap(),
            "v1"
        );

        // Advance the remote branch tip to v2.
        std::fs::write(seed.join("VERSION"), "v2").unwrap();
        git(&["commit", "-am", "v2"], &seed);
        git(&["push", "origin", "main"], &seed);

        // Second ensure → cache HIT on (proj, main); must refresh to v2.
        let e2 = cache.ensure("proj", remote_url, "main").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(e2.gem_path.join("VERSION")).unwrap(),
            "v2",
            "mutable branch ref must refresh to the remote tip on cache hit"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
