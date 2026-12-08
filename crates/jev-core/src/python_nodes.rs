use indexmap::IndexMap;
use jev_sdk::Criteria;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::run_context::PythonNode;
use crate::types::Result;

#[must_use]
pub fn node(kind: &str, fields: Value) -> PythonNode {
    let mut map = Map::new();
    map.insert("_type".to_owned(), Value::from(kind));
    if let Value::Object(fields) = fields {
        map.extend(fields);
    }
    Value::Object(map)
}

#[must_use]
pub fn name(id: &str, store: bool) -> PythonNode {
    node(
        "Name",
        json!({ "id": id, "ctx": node(if store { "Store" } else { "Load" }, json!({})) }),
    )
}

#[must_use]
pub fn arg(id: &str) -> PythonNode {
    node(
        "arg",
        json!({ "arg": id, "annotation": null, "type_comment": null }),
    )
}

#[must_use]
pub fn function_def(id: &str, parameters: Vec<PythonNode>, body: Vec<PythonNode>) -> PythonNode {
    node(
        "FunctionDef",
        json!({
            "name": id,
            "args": node("arguments", json!({ "posonlyargs": [], "args": parameters, "vararg": null, "kwonlyargs": [], "kw_defaults": [], "kwarg": null, "defaults": [] })),
            "body": body,
            "decorator_list": [],
            "returns": null,
            "type_comment": null,
            "type_params": [],
        }),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PythonType {
    String,
    Number,
    Bool,
    List,
    None,
    Unknown,
}

impl PythonType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Bool => "bool",
            Self::List => "list",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SymbolKind {
    Builtin,
    Variable,
    Parameter,
    Function,
    Module,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Symbol {
    pub kind: SymbolKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arity: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<&'static [PythonType]>,
}

impl Symbol {
    #[must_use]
    pub const fn of(kind: SymbolKind) -> Self {
        Self {
            kind,
            arity: None,
            params: None,
        }
    }

    #[must_use]
    pub const fn function(arity: u64) -> Self {
        Self {
            kind: SymbolKind::Function,
            arity: Some(arity),
            params: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Scope<'p> {
    pub names: IndexMap<String, Symbol>,
    pub parent: Option<&'p Scope<'p>>,
    pub function: bool,
    pub looping: bool,
}

impl<'p> Scope<'p> {
    #[must_use]
    pub fn child(&'p self, function: bool, looping: bool) -> Self {
        Self {
            names: IndexMap::new(),
            parent: Some(self),
            function,
            looping,
        }
    }
}

pub trait Builder: Sync {
    fn pick(
        &self,
        slot: &str,
        scope: &Scope<'_>,
        criteria: Criteria,
    ) -> impl Future<Output = Result<String>> + Send;
    fn identifier(
        &self,
        slot: &str,
        scope: &Scope<'_>,
        exclude: &[String],
    ) -> impl Future<Output = Result<String>> + Send;
    fn block(
        &self,
        body: &mut Vec<PythonNode>,
        scope: &Scope<'_>,
        depth: usize,
        slot: &str,
    ) -> impl Future<Output = Result<()>> + Send;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Vocab {
    pub words: Vec<String>,
    pub identifiers: Vec<String>,
    pub strings: Vec<String>,
    pub numbers: Vec<f64>,
    pub purposes: Vec<String>,
    pub pieces: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Callable {
    pub arity: &'static [u64],
    pub params: &'static [PythonType],
    pub returns: Option<PythonType>,
}

const fn callable(
    arity: &'static [u64],
    params: &'static [PythonType],
    returns: Option<PythonType>,
) -> Callable {
    Callable {
        arity,
        params,
        returns,
    }
}

use PythonType::{Bool, List, Number, String as Str, Unknown};

const NONE: Option<PythonType> = Some(PythonType::None);

pub static BUILTINS: &[(&str, Callable)] = &[
    ("print", callable(&[0, 1, 2, 3], &[], NONE)),
    (
        "range",
        callable(&[1, 2, 3], &[Number, Number, Number], Some(List)),
    ),
    ("len", callable(&[1], &[], Some(Number))),
    ("str", callable(&[0, 1], &[], Some(Str))),
    ("int", callable(&[0, 1], &[], Some(Number))),
    ("float", callable(&[0, 1], &[], Some(Number))),
    ("list", callable(&[0, 1], &[], Some(List))),
    ("dict", callable(&[0], &[], Some(Unknown))),
    ("set", callable(&[0, 1], &[], Some(Unknown))),
    ("sum", callable(&[1, 2], &[List], Some(Number))),
    ("min", callable(&[1, 2, 3], &[], Some(Number))),
    ("max", callable(&[1, 2, 3], &[], Some(Number))),
    ("abs", callable(&[1], &[Number], Some(Number))),
    ("sorted", callable(&[1], &[List], Some(List))),
    ("enumerate", callable(&[1, 2], &[], Some(Unknown))),
    ("zip", callable(&[1, 2, 3], &[], Some(Unknown))),
    ("input", callable(&[0, 1], &[Str], Some(Str))),
    ("open", callable(&[1, 2, 3], &[Str, Str], Some(Unknown))),
];

pub static MODULES: &[(&str, &[(&str, Callable)])] = &[
    (
        "random",
        &[
            ("randint", callable(&[2], &[Number, Number], Some(Number))),
            (
                "randrange",
                callable(&[1, 2, 3], &[Number, Number, Number], Some(Number)),
            ),
            ("uniform", callable(&[2], &[Number, Number], Some(Number))),
            ("random", callable(&[0], &[], Some(Number))),
            ("choice", callable(&[1], &[List], None)),
            ("sample", callable(&[2], &[List, Number], Some(List))),
            ("shuffle", callable(&[1], &[List], NONE)),
            ("seed", callable(&[0, 1], &[], NONE)),
        ],
    ),
    (
        "math",
        &[
            ("sqrt", callable(&[1], &[Number], Some(Number))),
            ("floor", callable(&[1], &[Number], Some(Number))),
            ("ceil", callable(&[1], &[Number], Some(Number))),
            ("fabs", callable(&[1], &[Number], Some(Number))),
            ("factorial", callable(&[1], &[Number], Some(Number))),
            ("gcd", callable(&[2], &[Number, Number], Some(Number))),
            ("pow", callable(&[2], &[Number, Number], Some(Number))),
            ("log", callable(&[1, 2], &[Number, Number], Some(Number))),
            ("sin", callable(&[1], &[Number], Some(Number))),
            ("cos", callable(&[1], &[Number], Some(Number))),
            ("isclose", callable(&[2], &[Number, Number], Some(Bool))),
        ],
    ),
    (
        "time",
        &[
            ("time", callable(&[0], &[], Some(Number))),
            ("perf_counter", callable(&[0], &[], Some(Number))),
            ("sleep", callable(&[1], &[Number], NONE)),
        ],
    ),
    (
        "os",
        &[
            ("getcwd", callable(&[0], &[], Some(Str))),
            ("getenv", callable(&[1, 2], &[Str, Str], Some(Str))),
            ("listdir", callable(&[0, 1], &[Str], Some(List))),
            ("mkdir", callable(&[1], &[Str], NONE)),
            ("makedirs", callable(&[1], &[Str], NONE)),
            ("remove", callable(&[1], &[Str], NONE)),
            ("rmdir", callable(&[1], &[Str], NONE)),
            ("rename", callable(&[2], &[Str, Str], NONE)),
        ],
    ),
    ("sys", &[("exit", callable(&[0, 1], &[Number], NONE))]),
    (
        "json",
        &[
            ("dumps", callable(&[1], &[], Some(Str))),
            ("loads", callable(&[1], &[Str], None)),
            ("dump", callable(&[2], &[], NONE)),
            ("load", callable(&[1], &[], None)),
        ],
    ),
    ("pathlib", &[("Path", callable(&[1], &[Str], None))]),
    (
        "datetime",
        &[
            (
                "datetime",
                callable(&[3, 4, 5, 6, 7], &[Number, Number, Number], None),
            ),
            ("date", callable(&[3], &[Number, Number, Number], None)),
            ("timedelta", callable(&[0, 1], &[], None)),
        ],
    ),
    (
        "collections",
        &[
            ("Counter", callable(&[0, 1], &[], None)),
            ("defaultdict", callable(&[1], &[], None)),
            ("deque", callable(&[0, 1], &[], None)),
        ],
    ),
    (
        "re",
        &[
            ("match", callable(&[2], &[Str, Str], None)),
            ("search", callable(&[2], &[Str, Str], None)),
            ("findall", callable(&[2], &[Str, Str], Some(List))),
            ("sub", callable(&[3], &[Str, Str, Str], Some(Str))),
            ("compile", callable(&[1], &[Str], None)),
        ],
    ),
    (
        "itertools",
        &[
            ("count", callable(&[0, 1, 2], &[Number, Number], None)),
            ("repeat", callable(&[1, 2], &[Unknown, Number], None)),
            ("chain", callable(&[1, 2], &[List, List], None)),
            ("product", callable(&[1, 2], &[List, List], None)),
            ("islice", callable(&[2, 3], &[List, Number, Number], None)),
        ],
    ),
];

#[must_use]
pub fn builtin_callable(id: &str) -> Option<&'static Callable> {
    BUILTINS
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, callable)| callable)
}

#[must_use]
pub fn module_members(module: &str) -> Option<&'static [(&'static str, Callable)]> {
    MODULES
        .iter()
        .find(|(name, _)| *name == module)
        .map(|(_, members)| *members)
}

#[must_use]
pub fn fits(expect: Option<PythonType>, actual: PythonType) -> bool {
    match expect {
        None | Some(PythonType::Unknown) => true,
        Some(expect) => actual == expect || actual == PythonType::Unknown,
    }
}

fn parameter_name(index: usize, count: u64) -> String {
    if count == 1 {
        return "x".to_owned();
    }
    ["a", "b", "c"]
        .get(index)
        .map_or_else(|| format!("arg{}", index + 1), |name| (*name).to_owned())
}

#[must_use]
pub fn member_label(module: &str, id: &str, callable: &Callable) -> String {
    let result = match callable.returns {
        None | Some(PythonType::Unknown) => String::new(),
        Some(returns) => format!(" -> {}", returns.as_str()),
    };
    if callable.arity.len() > 1 {
        let counts: Vec<String> = callable.arity.iter().map(u64::to_string).collect();
        return format!("{module}.{id}({} arguments){result}", counts.join(" or "));
    }
    let count = callable.arity.first().copied().unwrap_or(0);
    let params: Vec<String> = callable
        .params
        .iter()
        .take(usize::try_from(count).unwrap_or(usize::MAX))
        .enumerate()
        .map(|(index, kind)| format!("{}: {}", parameter_name(index, count), kind.as_str()))
        .collect();
    format!("{module}.{id}({}){result}", params.join(", "))
}

fn returns(callable: &Callable) -> PythonType {
    callable.returns.unwrap_or(PythonType::Unknown)
}

#[must_use]
pub fn member_criteria(module: &str, expect: Option<PythonType>) -> Criteria {
    let members = module_members(module).unwrap_or_default();
    let fitting: Vec<&(&str, Callable)> = members
        .iter()
        .filter(|(_, callable)| fits(expect, returns(callable)))
        .collect();
    let offered: Vec<&(&str, Callable)> = if fitting.is_empty() {
        members.iter().collect()
    } else {
        fitting
    };
    offered
        .into_iter()
        .map(|(id, callable)| ((*id).to_owned(), member_label(module, id, callable)))
        .collect()
}

#[must_use]
pub fn any_member_fits(expect: Option<PythonType>) -> bool {
    matches!(expect, None | Some(PythonType::Unknown))
        || MODULES.iter().any(|(_, members)| {
            members
                .iter()
                .any(|(_, callable)| fits(expect, returns(callable)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_criteria_narrow_by_expected_type_and_fall_back_to_every_member() {
        let numbers = member_criteria("random", Some(Number));
        assert_eq!(
            numbers.keys().cloned().collect::<Vec<_>>(),
            ["randint", "randrange", "uniform", "random", "choice"]
        );
        assert_eq!(
            numbers.get("randint").map(String::as_str),
            Some("random.randint(a: number, b: number) -> number")
        );
        assert_eq!(
            numbers.get("randrange").map(String::as_str),
            Some("random.randrange(1 or 2 or 3 arguments) -> number")
        );
        assert_eq!(member_criteria("sys", Some(Str)).len(), 1);
        assert!(any_member_fits(Some(Bool)));
        assert!(!fits(Some(Number), Str));
    }

    #[test]
    fn nodes_carry_their_type_first() {
        let target = name("x", true);
        assert_eq!(
            serde_json::to_string(&target).ok().as_deref(),
            Some(r#"{"_type":"Name","id":"x","ctx":{"_type":"Store"}}"#)
        );
    }
}
