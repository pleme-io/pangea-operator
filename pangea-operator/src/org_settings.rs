use serde::{Deserialize, Serialize};

use crate::org_resolve::{OrgCatalogue, RepoOverlay};

pub trait RepoSetting: Copy + Eq {
    const NAME: &'static str;
    const PATH: &'static str;
    const FIELD: &'static str;
    fn as_api(self) -> &'static str;
    fn declared(overlay: &RepoOverlay) -> Option<Self>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkPrApproval {
    FirstTimeContributorsNewToGithub,
    FirstTimeContributors,
    AllExternalContributors,
}

impl RepoSetting for ForkPrApproval {
    const NAME: &'static str = "fork_pr_approval";
    const PATH: &'static str = "fork-pr-contributor-approval";
    const FIELD: &'static str = "approval_policy";

    fn as_api(self) -> &'static str {
        match self {
            Self::FirstTimeContributorsNewToGithub => "first_time_contributors_new_to_github",
            Self::FirstTimeContributors => "first_time_contributors",
            Self::AllExternalContributors => "all_external_contributors",
        }
    }

    fn declared(overlay: &RepoOverlay) -> Option<Self> {
        overlay.fork_pr_approval
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionsAccessLevel {
    None,
    User,
    Organization,
    Enterprise,
}

impl RepoSetting for ActionsAccessLevel {
    const NAME: &'static str = "actions_access_level";
    const PATH: &'static str = "access";
    const FIELD: &'static str = "access_level";

    fn as_api(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::User => "user",
            Self::Organization => "organization",
            Self::Enterprise => "enterprise",
        }
    }

    fn declared(overlay: &RepoOverlay) -> Option<Self> {
        overlay.actions_access_level
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OrgActions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_pr_approval: Option<ForkPrApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_runner_group_allows_public_repositories: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OrgSection {
    #[serde(default)]
    pub actions: OrgActions,
}

pub const DEFAULT_RUNNER_GROUP_PUBLIC: &str = "default_runner_group_allows_public_repositories";
pub const ORG_FORK_PR_APPROVAL: &str = "org_fork_pr_approval";

impl OrgActions {
    pub fn validate(&self) -> Result<(), String> {
        if self.default_runner_group_allows_public_repositories == Some(true)
            && self.fork_pr_approval != Some(ForkPrApproval::AllExternalContributors)
        {
            return Err(format!(
                "organization.actions.{DEFAULT_RUNNER_GROUP_PUBLIC}: true needs organization.actions.fork_pr_approval: all_external_contributors, or a fork pull request of any public repository runs on the organization's runners unapproved"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingAction {
    Unchanged,
    Updated,
    WouldUpdate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingOutcome {
    pub repo: String,
    pub setting: &'static str,
    pub declared: String,
    pub before: String,
    pub after: String,
    pub action: SettingAction,
}

pub fn declared_settings<S: RepoSetting>(
    catalogue: &OrgCatalogue,
    only: Option<&[String]>,
) -> Result<Vec<(String, S)>, String> {
    Ok(catalogue
        .resolved_rows()?
        .into_iter()
        .filter(|(row, _)| only.is_none_or(|o| o.iter().any(|n| n == &row.name)))
        .filter_map(|(row, _)| S::declared(&row.overlay).map(|p| (row.name, p)))
        .collect())
}

#[must_use]
pub fn plan<S: RepoSetting>(declared: S, observed: &str, dry_run: bool) -> SettingAction {
    plan_value(declared.as_api(), observed, dry_run)
}

#[must_use]
pub fn plan_value(declared: &str, observed: &str, dry_run: bool) -> SettingAction {
    if observed == declared {
        SettingAction::Unchanged
    } else if dry_run {
        SettingAction::WouldUpdate
    } else {
        SettingAction::Updated
    }
}

fn endpoint<S: RepoSetting>(owner: &str, repo: &str) -> String {
    format!(
        "https://api.github.com/repos/{owner}/{repo}/actions/permissions/{}",
        S::PATH
    )
}

fn org_endpoint(owner: &str, path: &str) -> String {
    format!("https://api.github.com/orgs/{owner}/actions/{path}")
}

fn request(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    token: &str,
) -> reqwest::RequestBuilder {
    client
        .request(method, url)
        .header("User-Agent", "pangea-operator-org-settings")
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .bearer_auth(token)
}

async fn get_json(
    client: &reqwest::Client,
    url: &str,
    token: &str,
) -> Result<serde_json::Value, String> {
    let resp = request(client, reqwest::Method::GET, url, token)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("GET {url}: HTTP {status}"));
    }
    resp.json()
        .await
        .map_err(|e| format!("GET {url}: decoding body: {e}"))
}

async fn send_json(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    token: &str,
    body: serde_json::Value,
    needs: &str,
) -> Result<(), String> {
    let resp = request(client, method.clone(), url, token)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("{method} {url}: {e}"))?;
    match resp.status().as_u16() {
        200 | 204 => Ok(()),
        other => Err(format!(
            "{method} {url}: HTTP {other} (the credential needs {needs})"
        )),
    }
}

fn string_field(url: &str, body: &serde_json::Value, field: &str) -> Result<String, String> {
    body.get(field)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("GET {url}: no {field} in the response"))
}

pub async fn get_setting<S: RepoSetting>(
    client: &reqwest::Client,
    owner: &str,
    repo: &str,
    token: &str,
) -> Result<String, String> {
    let url = endpoint::<S>(owner, repo);
    let body = get_json(client, &url, token).await?;
    string_field(&url, &body, S::FIELD)
}

pub async fn put_setting<S: RepoSetting>(
    client: &reqwest::Client,
    owner: &str,
    repo: &str,
    token: &str,
    value: S,
) -> Result<(), String> {
    let url = endpoint::<S>(owner, repo);
    send_json(
        client,
        reqwest::Method::PUT,
        &url,
        token,
        serde_json::json!({ S::FIELD: value.as_api() }),
        "repository administration: write",
    )
    .await
}

pub async fn reconcile_setting<S: RepoSetting>(
    client: &reqwest::Client,
    catalogue: &OrgCatalogue,
    owner: &str,
    token: &str,
    only: Option<&[String]>,
    dry_run: bool,
) -> Result<Vec<SettingOutcome>, String> {
    let mut out = Vec::new();
    for (repo, declared) in declared_settings::<S>(catalogue, only)? {
        let before = get_setting::<S>(client, owner, &repo, token).await?;
        let action = plan(declared, &before, dry_run);
        let after = if action == SettingAction::Updated {
            put_setting(client, owner, &repo, token, declared).await?;
            let observed = get_setting::<S>(client, owner, &repo, token).await?;
            if observed != declared.as_api() {
                return Err(format!(
                    "{owner}/{repo}: PUT {}={} succeeded but GET reads {observed}",
                    S::FIELD,
                    declared.as_api()
                ));
            }
            observed
        } else {
            before.clone()
        };
        out.push(SettingOutcome {
            repo,
            setting: S::NAME,
            declared: declared.as_api().to_string(),
            before,
            after,
            action,
        });
    }
    Ok(out)
}

fn outcome(
    target: &str,
    setting: &'static str,
    declared: &str,
    before: String,
    after: String,
    action: SettingAction,
) -> SettingOutcome {
    SettingOutcome {
        repo: target.to_string(),
        setting,
        declared: declared.to_string(),
        before,
        after,
        action,
    }
}

async fn get_org_fork_pr_approval(
    client: &reqwest::Client,
    owner: &str,
    token: &str,
) -> Result<String, String> {
    let url = org_endpoint(owner, "permissions/fork-pr-contributor-approval");
    let body = get_json(client, &url, token).await?;
    string_field(&url, &body, ForkPrApproval::FIELD)
}

async fn reconcile_org_fork_pr_approval(
    client: &reqwest::Client,
    owner: &str,
    token: &str,
    declared: ForkPrApproval,
    dry_run: bool,
) -> Result<SettingOutcome, String> {
    let before = get_org_fork_pr_approval(client, owner, token).await?;
    let action = plan(declared, &before, dry_run);
    let after = if action == SettingAction::Updated {
        send_json(
            client,
            reqwest::Method::PUT,
            &org_endpoint(owner, "permissions/fork-pr-contributor-approval"),
            token,
            serde_json::json!({ ForkPrApproval::FIELD: declared.as_api() }),
            "organization administration: write",
        )
        .await?;
        let observed = get_org_fork_pr_approval(client, owner, token).await?;
        if observed != declared.as_api() {
            return Err(format!(
                "{owner}: PUT org approval_policy={} succeeded but GET reads {observed}",
                declared.as_api()
            ));
        }
        observed
    } else {
        before.clone()
    };
    Ok(outcome(
        owner,
        ORG_FORK_PR_APPROVAL,
        declared.as_api(),
        before,
        after,
        action,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerGroup {
    pub id: u64,
    pub name: String,
    pub allows_public_repositories: bool,
}

pub fn default_runner_group(listing: &serde_json::Value) -> Result<RunnerGroup, String> {
    listing
        .get("runner_groups")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .find(|g| g.get("default").and_then(serde_json::Value::as_bool) == Some(true))
        .and_then(|g| {
            Some(RunnerGroup {
                id: g.get("id")?.as_u64()?,
                name: g.get("name")?.as_str()?.to_string(),
                allows_public_repositories: g.get("allows_public_repositories")?.as_bool()?,
            })
        })
        .ok_or_else(|| "the runner group listing has no default group with id, name and allows_public_repositories".to_string())
}

async fn get_default_runner_group(
    client: &reqwest::Client,
    owner: &str,
    token: &str,
) -> Result<RunnerGroup, String> {
    let listing = get_json(client, &org_endpoint(owner, "runner-groups"), token).await?;
    default_runner_group(&listing)
}

async fn reconcile_default_runner_group(
    client: &reqwest::Client,
    owner: &str,
    token: &str,
    declared: bool,
    dry_run: bool,
) -> Result<SettingOutcome, String> {
    let group = get_default_runner_group(client, owner, token).await?;
    let before = group.allows_public_repositories.to_string();
    let action = plan_value(&declared.to_string(), &before, dry_run);
    let after = if action == SettingAction::Updated {
        send_json(
            client,
            reqwest::Method::PATCH,
            &org_endpoint(owner, &format!("runner-groups/{}", group.id)),
            token,
            serde_json::json!({ "name": group.name, "allows_public_repositories": declared }),
            "organization self-hosted runners: write",
        )
        .await?;
        let observed = get_default_runner_group(client, owner, token)
            .await?
            .allows_public_repositories;
        if observed != declared {
            return Err(format!(
                "{owner}: PATCH runner group {} allows_public_repositories={declared} succeeded but GET reads {observed}",
                group.id
            ));
        }
        observed.to_string()
    } else {
        before.clone()
    };
    Ok(outcome(
        owner,
        DEFAULT_RUNNER_GROUP_PUBLIC,
        &declared.to_string(),
        before,
        after,
        action,
    ))
}

pub async fn reconcile_org_settings(
    client: &reqwest::Client,
    actions: &OrgActions,
    owner: &str,
    token: &str,
    dry_run: bool,
) -> Result<Vec<SettingOutcome>, String> {
    actions.validate()?;
    let mut out = Vec::new();
    if let Some(policy) = actions.fork_pr_approval {
        out.push(reconcile_org_fork_pr_approval(client, owner, token, policy, dry_run).await?);
    }
    if let Some(public) = actions.default_runner_group_allows_public_repositories {
        out.push(reconcile_default_runner_group(client, owner, token, public, dry_run).await?);
    }
    Ok(out)
}

pub async fn reconcile_repo_settings(
    catalogue: &OrgCatalogue,
    owner: &str,
    token: &str,
    only: Option<&[String]>,
    dry_run: bool,
) -> Result<Vec<SettingOutcome>, String> {
    let client = reqwest::Client::new();
    let mut out = if only.is_none() {
        reconcile_org_settings(
            &client,
            &catalogue.organization.actions,
            owner,
            token,
            dry_run,
        )
        .await?
    } else {
        Vec::new()
    };
    out.extend(
        reconcile_setting::<ForkPrApproval>(&client, catalogue, owner, token, only, dry_run)
            .await?,
    );
    out.extend(
        reconcile_setting::<ActionsAccessLevel>(&client, catalogue, owner, token, only, dry_run)
            .await?,
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalogue(yaml: &str) -> OrgCatalogue {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn the_policy_parses_as_the_api_spells_it_and_refuses_anything_else() {
        let c = catalogue(
            "repos:\n  - name: helmworks\n    fork_pr_approval: all_external_contributors\n  - name: other\n",
        );
        assert_eq!(
            declared_settings::<ForkPrApproval>(&c, None).unwrap(),
            vec![(
                "helmworks".to_string(),
                ForkPrApproval::AllExternalContributors
            )]
        );
        assert!(serde_yaml::from_str::<OrgCatalogue>(
            "repos:\n  - name: x\n    fork_pr_approval: everybody\n"
        )
        .is_err());
    }

    #[test]
    fn a_workspace_default_reaches_every_row_and_a_row_overrides_it() {
        let c = catalogue(
            "repo_defaults:\n  fork_pr_approval: first_time_contributors\nrepos:\n  - name: a\n  - name: b\n    fork_pr_approval: all_external_contributors\n",
        );
        assert_eq!(
            declared_settings::<ForkPrApproval>(&c, None).unwrap(),
            vec![
                ("a".to_string(), ForkPrApproval::FirstTimeContributors),
                ("b".to_string(), ForkPrApproval::AllExternalContributors),
            ]
        );
        let only = vec!["b".to_string()];
        assert_eq!(
            declared_settings::<ForkPrApproval>(&c, Some(&only))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn organization_actions_parse_strictly_and_absent_means_unmanaged() {
        let c = catalogue(
            "organization:\n  name: pleme-io\n  settings:\n    billing_email: x\n  actions:\n    fork_pr_approval: all_external_contributors\n    default_runner_group_allows_public_repositories: true\nrepos: []\n",
        );
        assert_eq!(
            c.organization.actions,
            OrgActions {
                fork_pr_approval: Some(ForkPrApproval::AllExternalContributors),
                default_runner_group_allows_public_repositories: Some(true),
            }
        );
        assert_eq!(
            catalogue("repos: []\n").organization.actions,
            OrgActions::default()
        );
        assert!(serde_yaml::from_str::<OrgCatalogue>(
            "organization:\n  actions:\n    allow_public_runners: true\n"
        )
        .is_err());
    }

    #[test]
    fn public_runners_without_the_fork_guard_are_refused() {
        let open = |policy| OrgActions {
            fork_pr_approval: policy,
            default_runner_group_allows_public_repositories: Some(true),
        };
        assert!(open(None).validate().is_err());
        assert!(open(Some(ForkPrApproval::FirstTimeContributors))
            .validate()
            .is_err());
        assert!(open(Some(ForkPrApproval::AllExternalContributors))
            .validate()
            .is_ok());
        assert!(OrgActions {
            fork_pr_approval: None,
            default_runner_group_allows_public_repositories: Some(false),
        }
        .validate()
        .is_ok());
        assert!(OrgActions::default().validate().is_ok());
    }

    #[test]
    fn the_default_runner_group_is_found_by_its_flag_not_its_position() {
        let listing = serde_json::json!({"runner_groups": [
            {"id": 3, "name": "rio-builders", "default": false, "allows_public_repositories": false},
            {"id": 1, "name": "Default", "default": true, "allows_public_repositories": false}
        ]});
        assert_eq!(
            default_runner_group(&listing).unwrap(),
            RunnerGroup {
                id: 1,
                name: "Default".into(),
                allows_public_repositories: false
            }
        );
        assert!(default_runner_group(&serde_json::json!({"runner_groups": []})).is_err());
        assert_eq!(
            org_endpoint("pleme-io", "runner-groups/1"),
            "https://api.github.com/orgs/pleme-io/actions/runner-groups/1"
        );
        assert_eq!(plan_value("true", "false", false), SettingAction::Updated);
        assert_eq!(plan_value("true", "true", false), SettingAction::Unchanged);
    }

    #[test]
    fn plan_writes_only_on_a_difference_and_never_on_a_dry_run() {
        let p = ForkPrApproval::AllExternalContributors;
        assert_eq!(
            plan(p, "all_external_contributors", false),
            SettingAction::Unchanged
        );
        assert_eq!(
            plan(p, "first_time_contributors", false),
            SettingAction::Updated
        );
        assert_eq!(
            plan(p, "first_time_contributors", true),
            SettingAction::WouldUpdate
        );
    }

    #[test]
    fn every_policy_round_trips_through_its_api_spelling() {
        for p in [
            ForkPrApproval::FirstTimeContributorsNewToGithub,
            ForkPrApproval::FirstTimeContributors,
            ForkPrApproval::AllExternalContributors,
        ] {
            let parsed: ForkPrApproval =
                serde_json::from_value(serde_json::json!(p.as_api())).unwrap();
            assert_eq!(parsed, p);
        }
    }

    #[test]
    fn the_access_level_parses_as_the_api_spells_it_and_refuses_anything_else() {
        let c = catalogue(
            "repos:\n  - name: pleme-actions\n    actions_access_level: organization\n  - name: other\n",
        );
        assert_eq!(
            declared_settings::<ActionsAccessLevel>(&c, None).unwrap(),
            vec![(
                "pleme-actions".to_string(),
                ActionsAccessLevel::Organization
            )]
        );
        assert!(declared_settings::<ForkPrApproval>(&c, None)
            .unwrap()
            .is_empty());
        assert!(serde_yaml::from_str::<OrgCatalogue>(
            "repo_defaults:\n  actions_access_level: everyone\n"
        )
        .is_err());
    }

    #[test]
    fn every_access_level_round_trips_through_its_api_spelling() {
        for l in [
            ActionsAccessLevel::None,
            ActionsAccessLevel::User,
            ActionsAccessLevel::Organization,
            ActionsAccessLevel::Enterprise,
        ] {
            let parsed: ActionsAccessLevel =
                serde_json::from_value(serde_json::json!(l.as_api())).unwrap();
            assert_eq!(parsed, l);
        }
        assert_eq!(
            endpoint::<ActionsAccessLevel>("pleme-io", "pleme-actions"),
            "https://api.github.com/repos/pleme-io/pleme-actions/actions/permissions/access"
        );
    }
}
