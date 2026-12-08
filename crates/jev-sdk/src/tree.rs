use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::{BoxFuture, try_join_all};
use indexmap::IndexMap;

use crate::decisions::{Criteria, DecisionSession, JsonObject};
use crate::error::{Error, ResourceKind, Result};

const MAX_PRODUCTIONS_PER_SLOT: usize = 255;
const DEFAULT_SLOT_LIMIT: usize = 10_000;

pub type Children<T> = IndexMap<String, Slot<T>>;
type Build<T> = Box<dyn FnOnce() -> BoxFuture<'static, Result<T>> + Send>;
type Expand<T> = Box<dyn FnOnce() -> BoxFuture<'static, Result<Children<T>>> + Send>;
type Assemble<T> = Box<dyn FnOnce(IndexMap<String, T>) -> BoxFuture<'static, Result<T>> + Send>;

pub enum Body<T> {
    Complete(Build<T>),
    Branch(Expand<T>, Assemble<T>),
}

pub struct Production<T> {
    pub id: String,
    pub description: String,
    pub body: Body<T>,
}

pub struct Slot<T> {
    pub id: String,
    pub description: String,
    pub productions: Vec<Production<T>>,
}

impl<T> fmt::Debug for Body<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Complete(_) => f.write_str("Body::Complete(..)"),
            Self::Branch(_, _) => f.write_str("Body::Branch(..)"),
        }
    }
}

impl<T> fmt::Debug for Production<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Production")
            .field("id", &self.id)
            .field("description", &self.description)
            .field("body", &self.body)
            .finish()
    }
}

impl<T> fmt::Debug for Slot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Slot")
            .field("id", &self.id)
            .field("description", &self.description)
            .field("productions", &self.productions)
            .finish()
    }
}

pub fn complete<T, F, Fut>(
    id: impl Into<String>,
    description: impl Into<String>,
    build: F,
) -> Production<T>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T>> + Send + 'static,
{
    Production {
        id: id.into(),
        description: description.into(),
        body: Body::Complete(Box::new(move || Box::pin(build()))),
    }
}

pub fn branch<T, E, EF, A, AF>(
    id: impl Into<String>,
    description: impl Into<String>,
    expand: E,
    assemble: A,
) -> Production<T>
where
    E: FnOnce() -> EF + Send + 'static,
    EF: Future<Output = Result<Children<T>>> + Send + 'static,
    A: FnOnce(IndexMap<String, T>) -> AF + Send + 'static,
    AF: Future<Output = Result<T>> + Send + 'static,
{
    Production {
        id: id.into(),
        description: description.into(),
        body: Body::Branch(
            Box::new(move || Box::pin(expand())),
            Box::new(move |children| Box::pin(assemble(children))),
        ),
    }
}

#[derive(Debug, PartialEq)]
pub enum TreeOutcome<T> {
    Completed(T),
    Invalid(String),
    Failed(Error),
}

pub type SlotHook = Arc<dyn Fn(&str, &str) -> Result<JsonObject> + Send + Sync>;
pub type InstructionHook = Arc<dyn Fn(&str, &str) -> Result<String> + Send + Sync>;

#[derive(Clone)]
pub struct TreeOptions {
    pub state: Option<SlotHook>,
    pub instructions: Option<InstructionHook>,
    pub max_slots: usize,
}

impl fmt::Debug for TreeOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TreeOptions")
            .field("state", &self.state.as_ref().map(|_| "<fn>"))
            .field("instructions", &self.instructions.as_ref().map(|_| "<fn>"))
            .field("max_slots", &self.max_slots)
            .finish()
    }
}

impl Default for TreeOptions {
    fn default() -> Self {
        Self {
            state: None,
            instructions: None,
            max_slots: DEFAULT_SLOT_LIMIT,
        }
    }
}

struct Registry {
    ids: HashSet<String>,
}

#[derive(Clone)]
struct Runner {
    session: DecisionSession,
    options: TreeOptions,
    registry: Arc<Mutex<Registry>>,
}

enum Resolution<T> {
    Value(T),
    Rejected(String),
}

fn definition_error(message: String) -> Error {
    Error::failed(message)
}

fn check_name(kind: &str, id: &str) -> Result<()> {
    if id.trim().is_empty() {
        return Err(definition_error(format!(
            "{kind} IDs must be non-empty strings."
        )));
    }
    if id.contains('/') {
        return Err(definition_error(format!(
            "{kind} ID \"{id}\" cannot contain \"/\"."
        )));
    }
    Ok(())
}

impl Runner {
    fn admit<T>(&self, slot: &Slot<T>) -> Result<()> {
        check_name("Slot", &slot.id)?;
        if slot.description.trim().is_empty() {
            return Err(definition_error(format!(
                "Slot \"{}\" requires a description.",
                slot.id
            )));
        }
        if slot.productions.len() > MAX_PRODUCTIONS_PER_SLOT {
            return Err(definition_error(format!(
                "Slot \"{}\" cannot contain more than {MAX_PRODUCTIONS_PER_SLOT} productions.",
                slot.id
            )));
        }
        let mut seen = HashSet::new();
        for production in &slot.productions {
            check_name("Production", &production.id)?;
            if !seen.insert(production.id.as_str()) {
                return Err(definition_error(format!(
                    "Slot \"{}\" contains duplicate production identity: {}.",
                    slot.id, production.id
                )));
            }
            if production.description.trim().is_empty() {
                return Err(definition_error(format!(
                    "Production \"{}\" requires a description.",
                    production.id
                )));
            }
        }
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        if !registry.ids.insert(slot.id.clone()) {
            return Err(definition_error(format!(
                "Tree grammar contains duplicate slot identity: {}.",
                slot.id
            )));
        }
        if registry.ids.len() > self.options.max_slots {
            return Err(definition_error(format!(
                "Tree grammar exceeds the static slot preflight budget ({}).",
                self.options.max_slots
            )));
        }
        Ok(())
    }

    fn resolve<T: Send + 'static>(
        self,
        mut slot: Slot<T>,
    ) -> BoxFuture<'static, Result<Resolution<T>>> {
        Box::pin(async move {
            self.admit(&slot)?;
            self.session.resources().reserve(ResourceKind::Nodes, 1)?;
            if slot.productions.is_empty() {
                return Ok(Resolution::Rejected(format!(
                    "Slot \"{}\" has no valid productions.",
                    slot.id
                )));
            }
            let index = if slot.productions.len() == 1 {
                0
            } else {
                let state = match &self.options.state {
                    Some(hook) => hook(&slot.id, &slot.description)?,
                    None => JsonObject::from_iter([("slot".to_owned(), slot.id.clone().into())]),
                };
                let instructions = match &self.options.instructions {
                    Some(hook) => hook(&slot.id, &slot.description)?,
                    None => format!("Choose a production for {}.", slot.description),
                };
                let criteria: Criteria = slot
                    .productions
                    .iter()
                    .map(|production| (production.id.clone(), production.description.clone()))
                    .collect();
                let decision = self
                    .session
                    .choose(&state, &instructions, &criteria)
                    .await?;
                slot.productions
                    .iter()
                    .position(|production| production.id == decision.value)
                    .ok_or_else(|| {
                        Error::invalid(format!(
                            "Jev returned an unavailable production: {}",
                            decision.value
                        ))
                    })?
            };
            let production = slot.productions.swap_remove(index);
            match production.body {
                Body::Complete(build) => Ok(Resolution::Value(build().await?)),
                Body::Branch(expand, assemble) => {
                    let children = expand().await?;
                    if children.is_empty() {
                        return Err(definition_error(format!(
                            "Branch production \"{}\" requires at least one child slot.",
                            production.id
                        )));
                    }
                    let mut names = Vec::with_capacity(children.len());
                    let mut pending = Vec::with_capacity(children.len());
                    for (name, child) in children {
                        if name.trim().is_empty() {
                            return Err(definition_error(format!(
                                "Branch production \"{}\" has an unnamed child slot.",
                                production.id
                            )));
                        }
                        names.push(name);
                        pending.push(self.clone().resolve(child));
                    }
                    let mut values = IndexMap::with_capacity(names.len());
                    for (name, resolution) in names.into_iter().zip(try_join_all(pending).await?) {
                        match resolution {
                            Resolution::Value(value) => {
                                values.insert(name, value);
                            }
                            Resolution::Rejected(detail) => {
                                return Ok(Resolution::Rejected(detail));
                            }
                        }
                    }
                    Ok(Resolution::Value(assemble(values).await?))
                }
            }
        })
    }
}

pub async fn run_tree<T: Send + 'static>(
    root: Slot<T>,
    session: &DecisionSession,
    options: TreeOptions,
) -> TreeOutcome<T> {
    let runner = Runner {
        session: session.clone(),
        options,
        registry: Arc::new(Mutex::new(Registry {
            ids: HashSet::new(),
        })),
    };
    match runner.resolve(root).await {
        Ok(Resolution::Value(value)) => TreeOutcome::Completed(value),
        Ok(Resolution::Rejected(detail)) => TreeOutcome::Invalid(detail),
        Err(error) => TreeOutcome::Failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decisions::SessionOptions;
    use crate::testing::{ScriptedProvider, choice_answer, response};
    use serde_json::json;

    fn leaf(id: &str, value: &'static str) -> Production<String> {
        complete(id, format!("emit {value}"), move || async move {
            Ok(value.to_owned())
        })
    }

    #[tokio::test]
    async fn branches_expand_children_and_assemble_in_declared_order() {
        let provider = ScriptedProvider::new(vec![
            response(
                json!({ "selection": choice_answer("pair", &[("single", 0.1), ("pair", 0.9)]) }),
            ),
            response(json!({ "selection": choice_answer("b", &[("a", 0.4), ("b", 0.6)]) })),
        ]);
        let session = DecisionSession::new(provider, SessionOptions::default());
        let root = Slot {
            id: "root".into(),
            description: "the root".into(),
            productions: vec![
                leaf("single", "x"),
                branch(
                    "pair",
                    "two children",
                    || async {
                        let mut children = Children::new();
                        children.insert(
                            "left".into(),
                            Slot {
                                id: "left".into(),
                                description: "left".into(),
                                productions: vec![leaf("a", "1"), leaf("b", "2")],
                            },
                        );
                        children.insert(
                            "right".into(),
                            Slot {
                                id: "right".into(),
                                description: "right".into(),
                                productions: vec![leaf("only", "3")],
                            },
                        );
                        Ok(children)
                    },
                    |values| async move { Ok(values.values().cloned().collect::<Vec<_>>().join("+")) },
                ),
            ],
        };
        assert_eq!(
            run_tree(root, &session, TreeOptions::default()).await,
            TreeOutcome::Completed("2+3".to_owned())
        );
        assert_eq!(session.resources().snapshot().used.decisions, 2);
    }

    #[tokio::test]
    async fn empty_slots_are_invalid_and_bad_definitions_fail() {
        let session =
            DecisionSession::new(ScriptedProvider::new(vec![]), SessionOptions::default());
        let empty: Slot<String> = Slot {
            id: "s".into(),
            description: "s".into(),
            productions: vec![],
        };
        assert_eq!(
            run_tree(empty, &session, TreeOptions::default()).await,
            TreeOutcome::Invalid("Slot \"s\" has no valid productions.".into())
        );
        let bad = Slot {
            id: "a/b".into(),
            description: "s".into(),
            productions: vec![leaf("x", "x")],
        };
        let TreeOutcome::Failed(error) = run_tree(bad, &session, TreeOptions::default()).await
        else {
            panic!("expected a definition failure");
        };
        assert_eq!(error.message(), "Slot ID \"a/b\" cannot contain \"/\".");
    }
}
