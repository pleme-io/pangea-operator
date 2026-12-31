//! GraphQL schema definition and server setup.

use async_graphql::Schema;
use async_graphql_axum::{GraphQLRequest, GraphQLResponse};
use axum::{
    body::Body,
    extract::State,
    http::{header::AUTHORIZATION, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use kube::Client;
use std::{env, net::SocketAddr, sync::Arc};
use tokio::net::TcpListener;
use tracing::{error, info, warn};

use super::resolvers::{GraphQLContext, MutationRoot, QueryRoot, SubscriptionRoot};
use crate::error::Result;

/// The Pangea GraphQL schema type.
pub type PangeaSchema = Schema<QueryRoot, MutationRoot, SubscriptionRoot>;

#[derive(Clone, PartialEq, Eq)]
pub enum Access {
    Closed,
    Token(String),
    Open,
}

impl Access {
    #[must_use]
    pub fn of(token: Option<String>, open: bool) -> Self {
        match token.filter(|t| !t.trim().is_empty()) {
            Some(token) => Self::Token(token),
            None if open => Self::Open,
            None => Self::Closed,
        }
    }

    fn refusal(&self, authorization: Option<&str>) -> Option<(StatusCode, &'static str)> {
        match self {
            Self::Open => None,
            Self::Closed => Some((
                StatusCode::FORBIDDEN,
                "this API is closed: set PANGEA_API_TOKEN, or PANGEA_GRAPHQL_OPEN=true to serve it without a login",
            )),
            Self::Token(token) => {
                let sent = authorization.and_then(|h| h.strip_prefix("Bearer "));
                let same = sent.is_some_and(|sent| {
                    blake3::hash(sent.as_bytes()) == blake3::hash(token.as_bytes())
                });
                (!same).then_some((StatusCode::UNAUTHORIZED, "a token is needed"))
            }
        }
    }
}

/// API configuration for authentication.
#[derive(Clone)]
pub struct ApiConfig {
    pub access: Access,
    /// Whether to allow playground access (disabled in production).
    pub enable_playground: bool,
}

impl ApiConfig {
    /// Load configuration from environment variables.
    pub fn from_env() -> Self {
        let open = env::var("PANGEA_GRAPHQL_OPEN").is_ok_and(|v| v == "true" || v == "1");
        let access = Access::of(env::var("PANGEA_API_TOKEN").ok(), open);
        let enable_playground = env::var("PANGEA_ENABLE_PLAYGROUND")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(true)
            && access != Access::Closed;
        match access {
            Access::Closed => info!("the GraphQL API is closed: no PANGEA_API_TOKEN"),
            Access::Token(_) => {}
            Access::Open => warn!("the GraphQL API is served without a login"),
        }

        Self {
            access,
            enable_playground,
        }
    }
}

/// Shared application state.
#[derive(Clone)]
pub struct AppState {
    pub schema: PangeaSchema,
    pub config: ApiConfig,
}

/// Build the GraphQL schema.
pub fn build_schema(client: Client) -> PangeaSchema {
    let context = GraphQLContext::new(client);

    Schema::build(QueryRoot, MutationRoot, SubscriptionRoot)
        .data(context)
        .finish()
}

/// Authentication middleware.
async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let sent = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok());
    match state.config.access.refusal(sent) {
        Some(refusal) => refusal.into_response(),
        None => next.run(request).await,
    }
}

/// GraphQL handler for queries and mutations.
async fn graphql_handler(
    State(state): State<Arc<AppState>>,
    req: GraphQLRequest,
) -> GraphQLResponse {
    state.schema.execute(req.into_inner()).await.into()
}

/// GraphQL Playground handler.
async fn graphql_playground(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if !state.config.enable_playground {
        return (StatusCode::NOT_FOUND, "Playground disabled").into_response();
    }

    axum::response::Html(async_graphql::http::playground_source(
        async_graphql::http::GraphQLPlaygroundConfig::new("/graphql")
            .subscription_endpoint("/graphql/ws"),
    ))
    .into_response()
}

/// WebSocket subscription handler.
async fn graphql_ws_handler(
    State(state): State<Arc<AppState>>,
    protocol: async_graphql_axum::GraphQLProtocol,
    websocket: axum::extract::WebSocketUpgrade,
) -> impl IntoResponse {
    let schema = state.schema.clone();
    websocket
        .protocols(["graphql-transport-ws", "graphql-ws"])
        .on_upgrade(move |socket| {
            async_graphql_axum::GraphQLWebSocket::new(socket, schema, protocol).serve()
        })
}

/// Create the GraphQL router with authentication.
pub fn graphql_router(schema: PangeaSchema) -> Router {
    router_with(schema, ApiConfig::from_env())
}

fn router_with(schema: PangeaSchema, config: ApiConfig) -> Router {
    let state = Arc::new(AppState { schema, config });

    // Protected routes (require auth)
    let protected_routes = Router::new()
        .route("/graphql", post(graphql_handler))
        .route("/graphql/ws", get(graphql_ws_handler))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    // Public routes (playground - can be disabled via config)
    let public_routes = Router::new().route("/graphql", get(graphql_playground));

    Router::new()
        .merge(protected_routes)
        .merge(public_routes)
        .with_state(state)
}

/// Run the GraphQL server.
pub async fn run_graphql_server(addr: SocketAddr, client: Client) -> Result<()> {
    let schema = build_schema(client);
    let app = graphql_router(schema);

    info!(%addr, "Starting GraphQL server");

    let listener = TcpListener::bind(addr).await.map_err(|e| {
        error!(error = %e, "Failed to bind GraphQL server");
        crate::Error::Io(e)
    })?;

    axum::serve(listener, app).await.map_err(|e| {
        error!(error = %e, "GraphQL server error");
        crate::Error::Io(e)
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn served(access: Access) -> (String, wiremock::MockServer) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let cluster = wiremock::MockServer::start().await;
        let client =
            Client::try_from(kube::Config::new(cluster.uri().parse().unwrap())).unwrap();
        let config = ApiConfig {
            access,
            enable_playground: false,
        };
        let app = router_with(build_schema(client), config);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/graphql", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, cluster)
    }

    async fn asked(url: &str, token: Option<&str>, query: &str) -> (u16, String) {
        let mut req = reqwest::Client::new()
            .post(url)
            .json(&serde_json::json!({ "query": query }));
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    }

    const PAUSE: &str = r#"mutation { suspend(input: {namespace: "n", name: "t"}, suspended: true) { name } }"#;

    #[tokio::test]
    async fn without_a_token_nothing_is_served_and_the_cluster_is_not_asked() {
        for (kind, access) in [
            Access::of(None, false),
            Access::of(Some(" ".into()), false),
            Access::Token("right".into()),
        ]
        .into_iter()
        .enumerate()
        {
            let (url, cluster) = served(access).await;
            for token in [None, Some("wrong"), Some("")] {
                let (status, _) = asked(&url, token, PAUSE).await;
                assert!(matches!(status, 401 | 403), "{kind} {token:?}: {status}");
            }
            assert!(cluster.received_requests().await.unwrap().is_empty());
        }
        let (url, cluster) = served(Access::Token("right".into())).await;
        assert_eq!(asked(&url, Some("right"), PAUSE).await.0, 200);
        assert_eq!(cluster.received_requests().await.unwrap().len(), 1);
        for empty in ["", " ", "\n"] {
            assert!(Access::of(Some(empty.into()), false) == Access::Closed);
        }
        assert!(Access::of(None, true) == Access::Open);
        assert!(Access::of(Some("t".into()), true) == Access::Token("t".into()));
    }

    #[tokio::test]
    async fn an_action_nothing_acts_on_is_an_error_and_writes_nothing() {
        let (url, cluster) = served(Access::Open).await;
        for action in [
            r#"approve(input: {namespace: "n", name: "t"}) { name }"#,
            r#"destroy(input: {namespace: "n", name: "t"}) { name }"#,
            r#"unlock(input: {namespace: "n", name: "t"})"#,
        ] {
            let (_, body) = asked(&url, None, &format!("mutation {{ {action} }}")).await;
            assert!(body.contains("not connected"), "{body}");
        }
        assert!(cluster.received_requests().await.unwrap().is_empty());
    }
}
