use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::python_worker::PythonWorker;
use crate::types::{DecisionIdentity, Error, Result};
use jev_sdk::DecisionAlternative;

pub type PythonNode = Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionKind {
    Leaf,
    Structural,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecisionPathEntry {
    pub decision_id: u64,
    pub question_key: String,
    pub identity: DecisionIdentity,
    pub chosen: String,
    pub alternatives: Vec<DecisionAlternative>,
    pub near_tie: bool,
    pub kind: DecisionKind,
    pub answer: Option<String>,
    pub answers: Option<IndexMap<String, String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PathChoice {
    pub choice: String,
    pub decision_id: u64,
    pub alternatives: Vec<DecisionAlternative>,
    pub near_tie: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecisionSeed {
    pub decision_id: u64,
    pub scope: String,
    pub question_key: String,
    pub identity: DecisionIdentity,
    pub chosen: String,
    pub alternatives: Vec<DecisionAlternative>,
    pub near_tie: bool,
    pub kind: Option<DecisionKind>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecisionSnapshot {
    pub decision_id: u64,
    pub chosen: String,
    pub answer: Option<String>,
    pub alternatives: Vec<DecisionAlternative>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSlot {
    pub slot: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<u64>,
    #[serde(rename = "decisionId", skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
}

pub type LineMap = IndexMap<u64, LineSlot>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub pkg: String,
    pub modules: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CachedUnit {
    pub name: String,
    pub arity: u64,
    pub purpose: String,
    pub params: Vec<String>,
    pub module: Option<String>,
    pub body: Option<Vec<PythonNode>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnitCacheEntry {
    pub task: String,
    pub layout: Option<Layout>,
    pub units: Vec<CachedUnit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationTask {
    pub task: String,
    pub project: bool,
}

#[derive(Clone, Default)]
pub struct RunStateSnapshot {
    units: HashMap<String, UnitCacheEntry>,
    kept: HashMap<String, u64>,
    candidates: HashMap<String, Vec<Vec<PythonNode>>>,
    tasks: HashMap<String, GenerationTask>,
    paths: IndexMap<String, Vec<u64>>,
    by_id: IndexMap<u64, DecisionPathEntry>,
}

#[derive(Default)]
struct Inner {
    units: HashMap<String, UnitCacheEntry>,
    lines: IndexMap<String, LineMap>,
    paths: IndexMap<String, Vec<u64>>,
    by_id: IndexMap<u64, DecisionPathEntry>,
    sources: HashMap<String, String>,
    candidates: HashMap<String, Vec<Vec<PythonNode>>>,
    kept: HashMap<String, u64>,
    tasks: HashMap<String, GenerationTask>,
    wave_bisections: HashMap<String, u64>,
    wave_blacklist: HashSet<String>,
    next_decision_id: u64,
    next_wave_id: u64,
    python: Option<Arc<PythonWorker>>,
    disposed: bool,
}

#[derive(Clone)]
pub struct RunContext {
    inner: Arc<Mutex<Inner>>,
}

pub const SEPARATOR: char = '\0';

#[must_use]
pub fn attempt_scope(
    field: &str,
    unit: Option<&str>,
    candidate: Option<u64>,
    target: Option<&str>,
) -> String {
    format!(
        "{}{SEPARATOR}{}{SEPARATOR}{}",
        target.unwrap_or(field),
        unit.unwrap_or_default(),
        candidate.map(|value| value.to_string()).unwrap_or_default()
    )
}

fn unit_key(target: &str, unit: &str) -> String {
    format!("{target}{SEPARATOR}{unit}")
}

fn rekey<V>(map: &mut HashMap<String, V>, from: &str, to: &str) {
    let keys: Vec<String> = map
        .keys()
        .filter(|key| key.starts_with(from))
        .cloned()
        .collect();
    for key in keys {
        if let Some(value) = map.remove(&key) {
            map.insert(format!("{to}{}", &key[from.len()..]), value);
        }
    }
}

impl Default for RunContext {
    fn default() -> Self {
        Self::new()
    }
}

impl RunContext {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                next_decision_id: 1,
                next_wave_id: 1,
                ..Inner::default()
            })),
        }
    }

    fn active(&self) -> Result<MutexGuard<'_, Inner>> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.disposed {
            return Err(Error::failed(
                "The run context has been disposed; create a new context for another run.",
            ));
        }
        Ok(guard)
    }

    #[must_use]
    pub fn is_disposed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .disposed
    }

    pub fn allocate_decision_id(&self) -> Result<u64> {
        let mut inner = self.active()?;
        let id = inner.next_decision_id;
        inner.next_decision_id += 1;
        Ok(id)
    }

    pub fn allocate_wave_id(&self) -> Result<u64> {
        let mut inner = self.active()?;
        let id = inner.next_wave_id;
        inner.next_wave_id += 1;
        Ok(id)
    }

    pub fn record_wave_bisection(&self, shape: &str) -> Result<bool> {
        let mut inner = self.active()?;
        let count = inner
            .wave_bisections
            .get(shape)
            .copied()
            .unwrap_or_default()
            + 1;
        inner.wave_bisections.insert(shape.to_owned(), count);
        if count >= 2 {
            inner.wave_blacklist.insert(shape.to_owned());
            return Ok(true);
        }
        Ok(false)
    }

    pub fn is_wave_shape_blacklisted(&self, shape: &str) -> Result<bool> {
        Ok(self.active()?.wave_blacklist.contains(shape))
    }

    pub fn begin_attempt(&self, scope: &str) -> Result<()> {
        self.invalidate_scope(scope)
    }

    pub fn invalidate_scope(&self, scope: &str) -> Result<()> {
        let mut inner = self.active()?;
        if let Some(ids) = inner.paths.shift_remove(scope) {
            for id in ids {
                inner.by_id.shift_remove(&id);
            }
        }
        Ok(())
    }

    pub fn invalidate_unit_attempts(&self, target: &str, unit: &str) -> Result<()> {
        let prefix = format!("{target}{SEPARATOR}{unit}{SEPARATOR}");
        let scopes: Vec<String> = self
            .active()?
            .paths
            .keys()
            .filter(|scope| scope.starts_with(&prefix))
            .cloned()
            .collect();
        for scope in scopes {
            self.invalidate_scope(&scope)?;
        }
        self.active()?.kept.remove(&unit_key(target, unit));
        Ok(())
    }

    pub fn record_kept_candidate(&self, target: &str, unit: &str, candidate: u64) -> Result<()> {
        self.active()?
            .kept
            .insert(unit_key(target, unit), candidate);
        Ok(())
    }

    pub fn kept_candidate(&self, target: &str, unit: &str) -> Result<Option<u64>> {
        Ok(self.active()?.kept.get(&unit_key(target, unit)).copied())
    }

    pub fn record_decision(&self, scope: &str, entry: DecisionPathEntry) -> Result<()> {
        let mut inner = self.active()?;
        let id = entry.decision_id;
        inner.paths.entry(scope.to_owned()).or_default().push(id);
        inner.by_id.insert(id, entry);
        Ok(())
    }

    pub fn path_for(&self, scope: &str) -> Result<Vec<DecisionPathEntry>> {
        let inner = self.active()?;
        Ok(inner
            .paths
            .get(scope)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| inner.by_id.get(id).cloned())
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn seed_decisions(&self, seeds: &[DecisionSeed]) -> Result<()> {
        for seed in seeds {
            self.record_decision(
                &seed.scope,
                DecisionPathEntry {
                    decision_id: seed.decision_id,
                    question_key: seed.question_key.clone(),
                    identity: seed.identity.clone(),
                    chosen: seed.chosen.clone(),
                    alternatives: seed.alternatives.clone(),
                    near_tie: seed.near_tie,
                    kind: seed.kind.unwrap_or(DecisionKind::Structural),
                    answer: None,
                    answers: None,
                },
            )?;
            let mut inner = self.active()?;
            if seed.decision_id >= inner.next_decision_id {
                inner.next_decision_id = seed.decision_id + 1;
            }
        }
        Ok(())
    }

    pub fn decision_entry(&self, decision_id: u64) -> Result<Option<DecisionPathEntry>> {
        Ok(self.active()?.by_id.get(&decision_id).cloned())
    }

    pub fn record_line(&self, path: &str, line: u64, slot: LineSlot) -> Result<()> {
        self.active()?
            .lines
            .entry(path.to_owned())
            .or_default()
            .insert(line, slot);
        Ok(())
    }

    pub fn record_line_map(&self, path: &str, slots: LineMap) -> Result<()> {
        self.active()?.lines.insert(path.to_owned(), slots);
        Ok(())
    }

    pub fn slot_at_line(&self, path: &str, line: u64) -> Result<Option<LineSlot>> {
        Ok(self
            .active()?
            .lines
            .get(path)
            .and_then(|map| map.get(&line))
            .cloned())
    }

    pub fn line_paths(&self) -> Result<Vec<String>> {
        Ok(self.active()?.lines.keys().cloned().collect())
    }

    pub fn lines_for(&self, path: &str) -> Result<Option<LineMap>> {
        Ok(self.active()?.lines.get(path).cloned())
    }

    pub fn record_source(&self, path: &str, source: &str) -> Result<()> {
        self.active()?
            .sources
            .insert(path.to_owned(), source.to_owned());
        Ok(())
    }

    pub fn source_for(&self, path: &str) -> Result<Option<String>> {
        Ok(self.active()?.sources.get(path).cloned())
    }

    pub fn adopt_written_file(&self, from: &str, to: &str) -> Result<()> {
        if from == to {
            return Ok(());
        }
        let mut inner = self.active()?;
        let from_prefix = format!("{from}{SEPARATOR}");
        let to_prefix = format!("{to}{SEPARATOR}");
        if let Some(mut lines) = inner.lines.shift_remove(from) {
            for slot in lines.values_mut() {
                if slot.target.as_deref() == Some(from) {
                    slot.target = Some(to.to_owned());
                }
                if let Some(scope) = slot.scope.as_mut()
                    && scope.starts_with(&from_prefix)
                {
                    *scope = format!("{to_prefix}{}", &scope[from_prefix.len()..]);
                }
            }
            inner.lines.insert(to.to_owned(), lines);
        }
        if let Some(source) = inner.sources.remove(from) {
            inner.sources.insert(to.to_owned(), source);
        }
        if let Some(units) = inner.units.remove(from) {
            inner.units.insert(to.to_owned(), units);
        }
        if let Some(task) = inner.tasks.remove(from) {
            inner.tasks.insert(to.to_owned(), task);
        }
        rekey(&mut inner.candidates, &from_prefix, &to_prefix);
        rekey(&mut inner.kept, &from_prefix, &to_prefix);
        let moved: Vec<String> = inner
            .paths
            .keys()
            .filter(|key| key.starts_with(&from_prefix))
            .cloned()
            .collect();
        for key in moved {
            let Some(ids) = inner.paths.shift_remove(&key) else {
                continue;
            };
            let next = format!("{to_prefix}{}", &key[from_prefix.len()..]);
            if let Some(replaced) = inner.paths.shift_remove(&next) {
                for id in replaced {
                    inner.by_id.shift_remove(&id);
                }
            }
            inner.paths.insert(next, ids);
        }
        Ok(())
    }

    pub fn snapshot_decisions(&self) -> Result<Vec<DecisionSnapshot>> {
        Ok(self
            .active()?
            .by_id
            .values()
            .map(|entry| DecisionSnapshot {
                decision_id: entry.decision_id,
                chosen: entry.chosen.clone(),
                answer: entry.answer.clone(),
                alternatives: entry.alternatives.clone(),
            })
            .collect())
    }

    pub fn restore_decisions(&self, snapshot: &[DecisionSnapshot]) -> Result<()> {
        let mut inner = self.active()?;
        for item in snapshot {
            if let Some(entry) = inner.by_id.get_mut(&item.decision_id) {
                entry.chosen.clone_from(&item.chosen);
                entry.answer.clone_from(&item.answer);
                entry.alternatives.clone_from(&item.alternatives);
            }
        }
        Ok(())
    }

    pub fn restore_file(
        &self,
        path: &str,
        source: Option<String>,
        lines: Option<LineMap>,
    ) -> Result<()> {
        let mut inner = self.active()?;
        match source {
            Some(source) => inner.sources.insert(path.to_owned(), source),
            None => inner.sources.remove(path),
        };
        match lines {
            Some(lines) => inner.lines.insert(path.to_owned(), lines),
            None => inner.lines.shift_remove(path),
        };
        Ok(())
    }

    pub fn retain_candidates(
        &self,
        target: &str,
        unit: &str,
        bodies: &[Vec<PythonNode>],
    ) -> Result<()> {
        if bodies.is_empty() {
            return Ok(());
        }
        self.active()?
            .candidates
            .entry(unit_key(target, unit))
            .or_default()
            .extend(bodies.iter().cloned());
        Ok(())
    }

    pub fn candidates_for(&self, target: &str, unit: &str) -> Result<Vec<Vec<PythonNode>>> {
        Ok(self
            .active()?
            .candidates
            .get(&unit_key(target, unit))
            .cloned()
            .unwrap_or_default())
    }

    pub fn units(&self, target: &str) -> Result<Option<UnitCacheEntry>> {
        Ok(self.active()?.units.get(target).cloned())
    }

    pub fn set_units(&self, target: &str, entry: Option<UnitCacheEntry>) -> Result<()> {
        let mut inner = self.active()?;
        match entry {
            Some(entry) => inner.units.insert(target.to_owned(), entry),
            None => inner.units.remove(target),
        };
        Ok(())
    }

    pub fn snapshot_run_state(&self) -> Result<RunStateSnapshot> {
        let inner = self.active()?;
        Ok(RunStateSnapshot {
            units: inner.units.clone(),
            kept: inner.kept.clone(),
            candidates: inner.candidates.clone(),
            tasks: inner.tasks.clone(),
            paths: inner.paths.clone(),
            by_id: inner.by_id.clone(),
        })
    }

    pub fn restore_run_state(&self, snapshot: RunStateSnapshot) -> Result<()> {
        let mut inner = self.active()?;
        inner.units = snapshot.units;
        inner.kept = snapshot.kept;
        inner.candidates = snapshot.candidates;
        inner.tasks = snapshot.tasks;
        inner.paths = snapshot.paths;
        inner.by_id = snapshot.by_id;
        Ok(())
    }

    pub fn record_generation_task(&self, target: &str, task: &str, project: bool) -> Result<()> {
        self.active()?.tasks.insert(
            target.to_owned(),
            GenerationTask {
                task: task.to_owned(),
                project,
            },
        );
        Ok(())
    }

    pub fn generation_task_for(&self, target: &str) -> Result<Option<GenerationTask>> {
        Ok(self.active()?.tasks.get(target).cloned())
    }

    pub fn consume_alternative(&self, decision_id: u64, label: &str) -> Result<bool> {
        let mut inner = self.active()?;
        let Some(entry) = inner.by_id.get_mut(&decision_id) else {
            return Ok(false);
        };
        if entry.chosen == label {
            return Ok(false);
        }
        label.clone_into(&mut entry.chosen);
        if let Some(answer) = entry
            .answers
            .as_ref()
            .and_then(|answers| answers.get(label))
        {
            entry.answer = Some(answer.clone());
        }
        entry
            .alternatives
            .retain(|alternative| alternative.label != label);
        Ok(true)
    }

    pub fn python_worker(&self) -> Result<Arc<PythonWorker>> {
        let mut inner = self.active()?;
        Ok(Arc::clone(
            inner
                .python
                .get_or_insert_with(|| Arc::new(PythonWorker::default())),
        ))
    }

    pub fn dispose(&self) {
        let python = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let python = inner.python.take();
            *inner = Inner {
                disposed: true,
                ..Inner::default()
            };
            python
        };
        if let Some(python) = python {
            python.dispose();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, chosen: &str) -> DecisionPathEntry {
        DecisionPathEntry {
            decision_id: id,
            question_key: "q".into(),
            identity: DecisionIdentity::default(),
            chosen: chosen.into(),
            alternatives: vec![
                DecisionAlternative {
                    label: "a".into(),
                    probability: 0.6,
                },
                DecisionAlternative {
                    label: "b".into(),
                    probability: 0.4,
                },
            ],
            near_tie: false,
            kind: DecisionKind::Structural,
            answer: None,
            answers: Some(IndexMap::from([("b".to_owned(), "B!".to_owned())])),
        }
    }

    #[test]
    fn scopes_invalidate_their_decisions_and_alternatives_are_consumed() {
        let context = RunContext::new();
        let scope = attempt_scope("content", Some("main"), Some(0), Some("main.py"));
        context
            .record_decision(&scope, entry(1, "a"))
            .unwrap_or_default();
        assert!(context.consume_alternative(1, "b").unwrap_or_default());
        let updated = context.decision_entry(1).ok().flatten();
        assert_eq!(
            updated.as_ref().map(|entry| entry.chosen.as_str()),
            Some("b")
        );
        assert_eq!(
            updated.and_then(|entry| entry.answer),
            Some("B!".to_owned())
        );
        context
            .invalidate_unit_attempts("main.py", "main")
            .unwrap_or_default();
        assert_eq!(context.decision_entry(1).ok().flatten(), None);
    }

    #[test]
    fn adopting_a_renamed_file_moves_its_state_and_disposal_blocks_use() {
        let context = RunContext::new();
        let scope = attempt_scope("content", Some("u"), None, Some("a.py"));
        context
            .record_decision(&scope, entry(1, "a"))
            .unwrap_or_default();
        context.record_source("a.py", "x").unwrap_or_default();
        context
            .record_line(
                "a.py",
                1,
                LineSlot {
                    slot: "s".into(),
                    target: Some("a.py".into()),
                    scope: Some(scope),
                    ..LineSlot::default()
                },
            )
            .unwrap_or_default();
        context
            .adopt_written_file("a.py", "b.py")
            .unwrap_or_default();
        assert_eq!(
            context.source_for("b.py").ok().flatten(),
            Some("x".to_owned())
        );
        let slot = context
            .slot_at_line("b.py", 1)
            .ok()
            .flatten()
            .unwrap_or_default();
        assert_eq!(slot.target.as_deref(), Some("b.py"));
        assert_eq!(
            context
                .path_for(&attempt_scope("content", Some("u"), None, Some("b.py")))
                .map(|path| path.len())
                .unwrap_or_default(),
            1
        );
        assert_eq!(context.record_wave_bisection("k").ok(), Some(false));
        assert_eq!(context.record_wave_bisection("k").ok(), Some(true));
        context.dispose();
        assert!(context.allocate_decision_id().is_err());
    }

    #[tokio::test]
    async fn disposing_the_context_stops_its_python_worker() {
        let context = RunContext::new();
        let worker = context.python_worker().unwrap();
        let tree = serde_json::json!({ "_type": "Module", "body": [], "type_ignores": [] });
        let call = crate::python_worker::PythonCall::new(&jev_sdk::signal::Signal::never());
        let operation = crate::python_worker::PythonOperation::Unparse;
        assert!(worker.run(operation, &tree, call.clone()).await.is_ok());
        assert!(worker.alive());
        context.dispose();
        assert!(!worker.alive());
        assert!(worker.run(operation, &tree, call.clone()).await.is_err());
        assert!(context.python_worker().is_err());
    }
}
