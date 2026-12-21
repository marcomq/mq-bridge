//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Decides whether a `websocket` route can answer on the connection task itself.

use crate::endpoints::handler_prefers_batches;
use crate::models::EndpointType;

pub(crate) enum WebSocketDirectRouteSupport {
    Supported,
    Unsupported(&'static str),
}

pub(crate) fn websocket_direct_route_support(route: &crate::models::Route) -> WebSocketDirectRouteSupport {
    let EndpointType::WebSocket(cfg) = &route.input.endpoint_type else {
        return WebSocketDirectRouteSupport::Unsupported("input is not websocket");
    };

    if cfg.execution_mode == crate::models::WebSocketExecutionMode::Routed {
        return WebSocketDirectRouteSupport::Unsupported("execution_mode is routed");
    }
    if !matches!(route.output.endpoint_type, EndpointType::Response(_)) {
        return WebSocketDirectRouteSupport::Unsupported("output is not response");
    }
    if !websocket_direct_route_options_allowed(&route.options) {
        return WebSocketDirectRouteSupport::Unsupported(
            "custom route options require routed mode",
        );
    }
    if !route.input.middlewares.is_empty() || !route.output.middlewares.is_empty() {
        return WebSocketDirectRouteSupport::Unsupported("middleware requires routed mode");
    }
    if cfg.execution_mode == crate::models::WebSocketExecutionMode::Auto
        && handler_prefers_batches(&route.output)
    {
        return WebSocketDirectRouteSupport::Unsupported("handler prefers batches");
    }

    WebSocketDirectRouteSupport::Supported
}

fn websocket_direct_route_options_allowed(options: &crate::models::RouteOptions) -> bool {
    options.are_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Endpoint;

    #[test]
    fn websocket_direct_route_support_requires_default_route_options() {
        let mut options = crate::models::RouteOptions::default();
        assert!(websocket_direct_route_options_allowed(&options));

        options.batch_size = 128;
        assert!(!websocket_direct_route_options_allowed(&options));
    }

    #[test]
    fn websocket_direct_route_support_respects_execution_mode_and_output() {
        let input = Endpoint::new(EndpointType::WebSocket(
            crate::models::WebSocketConfig::new("127.0.0.1:0"),
        ));
        let response_route = crate::models::Route::new(input.clone(), Endpoint::new_response());
        assert!(matches!(
            websocket_direct_route_support(&response_route),
            WebSocketDirectRouteSupport::Supported
        ));

        let memory_route = crate::models::Route::new(input.clone(), Endpoint::new_memory("ws", 1));
        assert!(matches!(
            websocket_direct_route_support(&memory_route),
            WebSocketDirectRouteSupport::Unsupported("output is not response")
        ));

        let routed_input = Endpoint::new(EndpointType::WebSocket(
            crate::models::WebSocketConfig::new("127.0.0.1:0")
                .with_execution_mode(crate::models::WebSocketExecutionMode::Routed),
        ));
        let routed_route = crate::models::Route::new(routed_input, Endpoint::new_response());
        assert!(matches!(
            websocket_direct_route_support(&routed_route),
            WebSocketDirectRouteSupport::Unsupported("execution_mode is routed")
        ));
    }
}
