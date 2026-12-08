use indexmap::IndexMap;

use crate::decisions::{ChoiceDecision, Criteria, DecisionSession, JsonObject};
use crate::error::{Error, Result};

#[derive(Debug)]
pub struct Route<V> {
    pub description: String,
    pub value: V,
}

#[derive(Debug)]
pub struct Router<V> {
    routes: IndexMap<String, Route<V>>,
}

#[derive(Debug)]
pub struct RouteSelection<'a, V> {
    pub key: String,
    pub value: &'a V,
    pub decision: ChoiceDecision,
}

impl<V> Router<V> {
    pub fn new(routes: IndexMap<String, Route<V>>) -> Result<Self> {
        if !(2..=255).contains(&routes.len()) {
            return Err(Error::failed("Router requires 2-255 routes."));
        }
        for (key, route) in &routes {
            if key.trim().is_empty() {
                return Err(Error::failed("Route keys must be non-empty strings."));
            }
            if route.description.trim().is_empty() {
                return Err(Error::failed(format!(
                    "Route \"{key}\" requires a description."
                )));
            }
        }
        Ok(Self { routes })
    }

    pub async fn select(
        &self,
        decisions: &DecisionSession,
        state: &JsonObject,
        instructions: &str,
    ) -> Result<RouteSelection<'_, V>> {
        let criteria: Criteria = self
            .routes
            .iter()
            .map(|(key, route)| (key.clone(), route.description.clone()))
            .collect();
        let decision = decisions.choose(state, instructions, &criteria).await?;
        let route = self.routes.get(&decision.value).ok_or_else(|| {
            Error::invalid(format!(
                "Jev returned an unavailable choice: {}",
                decision.value
            ))
        })?;
        Ok(RouteSelection {
            key: decision.value.clone(),
            value: &route.value,
            decision,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decisions::SessionOptions;
    use crate::testing::{ScriptedProvider, choice_answer, response};
    use serde_json::json;

    fn routes(entries: &[(&str, &str, u8)]) -> IndexMap<String, Route<u8>> {
        entries
            .iter()
            .map(|(key, description, value)| {
                (
                    (*key).to_owned(),
                    Route {
                        description: (*description).to_owned(),
                        value: *value,
                    },
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn three_routes_return_the_typed_value_and_metadata() {
        let provider = ScriptedProvider::new(vec![response(json!({
            "selection": choice_answer("refund", &[("bug", 0.1), ("refund", 0.8), ("other", 0.1)])
        }))]);
        let session = DecisionSession::new(provider, SessionOptions::default());
        let router = Router::new(routes(&[
            ("bug", "A defect", 1),
            ("refund", "Money back", 2),
            ("other", "Anything else", 3),
        ]))
        .unwrap();
        let selection = router
            .select(&session, &JsonObject::new(), "Route the ticket")
            .await
            .unwrap();
        assert_eq!(selection.key, "refund");
        assert_eq!(*selection.value, 2);
        assert!((selection.decision.probability - 0.8).abs() < 1e-9);
    }

    #[test]
    fn invalid_route_sets_fail_before_contacting_jev() {
        assert!(Router::new(routes(&[("only", "one", 1)])).is_err());
        assert!(Router::new(routes(&[(" ", "blank", 1), ("b", "b", 2)])).is_err());
        assert!(Router::new(routes(&[("a", "", 1), ("b", "b", 2)])).is_err());
    }
}
