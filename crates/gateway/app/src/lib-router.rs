//! The router assembly: every area's routes, mounted by tier behind their
//! walls.

use axum::Router;

#[cfg(feature = "stt")]
use super::auth;
#[cfg(feature = "local")]
use super::cache;
#[cfg(feature = "web-search")]
use super::web_search;
use super::{AppState, admin, health, models, registry, relay, speech};

/// Builds the gateway's axum router.
///
/// `bound` is the socket the server actually bound. When it is loopback,
/// the whole surface is wrapped in the shared host-authority wall
/// ([`shared_loopback::require_loopback_host`]), the DNS-rebinding
/// defense; a non-loopback bind installs nothing, since a LAN server has
/// no loopback allowlist to enforce. The [`Gateway::router`](crate::Gateway::router) seam passes
/// `None` and installs no host wall: with no bound socket there is no
/// authority to allowlist.
pub(super) fn build_router(state: AppState, bound: Option<std::net::SocketAddr>) -> Router {
    // The open tier: every area any admitted peer may reach, each mounted
    // by its own module. Feature-gated areas merge under the same gate
    // that compiles them, so a build with a feature off serves exactly
    // the space of a build with it on, minus that area.
    let router = Router::new()
        .merge(relay::routes())
        .merge(speech::routes())
        .merge(models::routes())
        .merge(health::routes())
        .merge(admin::open::routes());
    #[cfg(feature = "web-search")]
    let router = router.merge(web_search::routes());
    #[cfg(feature = "local")]
    let router = router.merge(cache::routes());
    // The walled tier reads secrets in plaintext, writes files, and
    // launches processes, so it sits behind the shared loopback wall in
    // every build: a non-loopback peer is refused with 403 before bearer
    // auth even runs. The wall is applied here, once, at the merge.
    let router = router.merge(
        admin::walled::routes()
            .route_layer(axum::middleware::from_fn(shared_loopback::require_loopback)),
    );
    // The SPA asset router arrives with the same loopback wall already
    // applied inside `routes()`; `nest_service` because the asset router
    // runs without gateway state.
    #[cfg(feature = "config-ui")]
    let router = router.nest_service("/config/", gateway_config_ui::routes());
    #[cfg(feature = "stt")]
    let speech_routes = state.speech.routes();
    let router = router.with_state(state.clone());
    #[cfg(feature = "stt")]
    let router = router.merge(
        speech_routes.route_layer(axum::middleware::from_fn_with_state(
            state,
            auth::authorize_stt_route,
        )),
    );
    // The registry is the enumerable form of the table just assembled;
    // logging it at debug level puts the mounted surface, tier by tier,
    // in the log of every build without anyone maintaining a list.
    for route in registry::all() {
        tracing::debug!(
            path = route.path,
            methods = ?route.methods,
            tier = ?route.tier,
            "route mounted"
        );
    }
    // The host-authority wall is the outermost layer, so a rebound
    // hostname is refused before any route logic runs.
    match bound {
        Some(bound) => router.layer(axum::middleware::from_fn_with_state(
            bound,
            shared_loopback::require_loopback_host,
        )),
        None => router,
    }
}
