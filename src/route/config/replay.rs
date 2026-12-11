//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Where a source resumes and what the delivery guarantee is.

use super::*;

impl Route {
    /// Whether this route's input can stamp a replay position, which is what `name_by: auto`
    /// resolves against. A `ref` input that cannot be resolved counts as no position, so `auto`
    /// falls back to `write_time` rather than failing the route on a naming choice.
    pub(super) fn source_has_position(&self) -> bool {
        self.resolved_input()
            .is_some_and(|input| supports_source_metadata(&input.endpoint_type))
    }

    /// The input with any `ref` chain followed, carrying the middlewares of every hop.
    /// `None` when a ref cannot be resolved.
    pub(super) fn resolved_input(&self) -> Option<Endpoint> {
        resolve_endpoint(&self.input, "").ok()
    }

    /// Returns the sink mechanism that makes replayed writes idempotent, when it can be
    /// established from configuration alone. This is informational: the route remains
    /// at-least-once internally, while the observable sink result is effectively-once.
    pub(super) fn inferred_idempotency_mechanism(&self, output: &Endpoint) -> Option<&'static str> {
        if output.handler.is_some() {
            return None;
        }
        if let EndpointType::Ref(name) = &output.endpoint_type {
            // Each `ref` can have its own handler, so follow them one by one. Not in a cycle.
            resolve_endpoint(output, "").ok()?;
            return self.inferred_idempotency_mechanism(&get_endpoint(name)?);
        }
        let input = self.resolved_input().map(|input| input.endpoint_type);
        idempotent_write(&output.endpoint_type, input.as_ref())
    }

    /// The delivery guarantee this route's configuration supports, as logged at startup.
    ///
    /// Conservative: `EffectivelyOnce` only for sink writes recognisable as idempotent from
    /// configuration alone, `AtMostOnce` only for inputs with no acknowledgement at all.
    /// Everything else is `AtLeastOnce`.
    pub fn delivery_guarantee(&self) -> DeliveryGuarantee {
        if let Err(error) = self.load_named_plugins() {
            tracing::warn!("failed to load a plugin this route names: {error:#}");
        }
        let relaxed =
            relax_object_naming("", self.source_has_position(), &self.input, &self.output)
                .ok()
                .flatten()
                .map(|(output, _)| output);
        self.inferred_delivery(relaxed.as_ref().unwrap_or(&self.output))
            .0
    }

    pub(super) fn inferred_delivery(
        &self,
        output: &Endpoint,
    ) -> (DeliveryGuarantee, Option<&'static str>) {
        if self
            .resolved_input()
            .is_some_and(|input| source_is_at_most_once(&input.endpoint_type))
        {
            return (DeliveryGuarantee::AtMostOnce, None);
        }
        match self.inferred_idempotency_mechanism(output) {
            Some(mechanism) => (DeliveryGuarantee::EffectivelyOnce, Some(mechanism)),
            None => (DeliveryGuarantee::AtLeastOnce, None),
        }
    }
}
