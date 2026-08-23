//! Config expression evaluation via minijinja.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use serde_yaml_ng::Value;
use serde_yaml_ng::value::{Tag, TaggedValue};

/// The evaluation environment: platform, base url and env vars.
#[derive(Clone, Debug, Default)]
pub struct EvalEnv {
    /// The current platform (e.g. `darwin`, `win32`).
    pub platform: String,
    /// The config base url.
    pub base_url: String,
    /// Environment variables visible to `env()`.
    pub env_vars: HashMap<String, String>,
}

/// An expression evaluation error.
#[derive(Debug, Clone)]
pub struct EvalError {
    /// The original expression.
    pub expr: String,
    /// The error message (with line/column when available).
    pub message: String,
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "failed to evaluate `{}`: {}", self.expr, self.message)
    }
}

/// Evaluates a single `!expr` string to a YAML value.
pub trait ConfigEvaluator: Send + Sync {
    /// Evaluates `expr` with `env`.
    fn evaluate(&self, expr: &str, env: &EvalEnv) -> Result<Value, EvalError>;
}

/// A minijinja function provider: registers one or more functions on a
/// fresh environment for each evaluation.
///
/// The provider runs once per `!expr` evaluation with the current
/// [`EvalEnv`], so custom functions can close over `env()` values, the
/// platform or the base url. The three built-in functions (`env`,
/// `platform`, `base_url`) are registered by
/// [`MinijinjaEvaluator::default`]; extra functions are appended with
/// [`MinijinjaEvaluator::with_function`] without touching the evaluator
/// core.
pub type MinijinjaFunction =
    Arc<dyn Fn(&mut minijinja::Environment<'static>, &EvalEnv) + Send + Sync>;

/// The default minijinja-based evaluator, extensible with custom functions.
pub struct MinijinjaEvaluator {
    functions: Vec<MinijinjaFunction>,
}

impl MinijinjaEvaluator {
    /// An evaluator with the built-in `env`/`platform`/`base_url` functions.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a function provider; the built-in functions stay registered.
    pub fn with_function(mut self, function: MinijinjaFunction) -> Self {
        self.functions.push(function);
        self
    }

    /// The registered function providers.
    pub fn functions(&self) -> &[MinijinjaFunction] {
        &self.functions
    }
}

impl Default for MinijinjaEvaluator {
    fn default() -> Self {
        Self {
            functions: vec![Arc::new(register_builtins)],
        }
    }
}

/// Registers the `env`/`platform`/`base_url` functions, bound to the
/// evaluation env of the current call.
fn register_builtins(environment: &mut minijinja::Environment<'static>, env: &EvalEnv) {
    let vars = env.env_vars.clone();
    environment.add_function("env", move |name: String| vars.get(&name).cloned());
    let platform = env.platform.clone();
    environment.add_function("platform", move || platform.clone());
    let base_url = env.base_url.clone();
    environment.add_function("base_url", move || base_url.clone());
}

impl ConfigEvaluator for MinijinjaEvaluator {
    fn evaluate(&self, expr: &str, env: &EvalEnv) -> Result<Value, EvalError> {
        let mut environment = minijinja::Environment::new();
        for function in &self.functions {
            function(&mut environment, env);
        }

        let compiled = environment
            .compile_expression(expr)
            .map_err(|error| EvalError {
                expr: expr.to_string(),
                message: error.to_string(),
            })?;
        let result = compiled
            .eval(minijinja::context! {})
            .map_err(|error| EvalError {
                expr: expr.to_string(),
                message: error.to_string(),
            })?;
        serde_yaml_ng::to_value(result).map_err(|error| EvalError {
            expr: expr.to_string(),
            message: error.to_string(),
        })
    }
}

/// Recursively evaluates every `!expr` tagged value in `value`.
pub fn evaluate_config(
    value: &Value,
    evaluator: &dyn ConfigEvaluator,
    env: &EvalEnv,
) -> Result<Value, EvalError> {
    match value {
        Value::Tagged(tagged) => {
            if tagged.tag == Tag::new("expr") {
                let expr = tagged.value.as_str().ok_or_else(|| EvalError {
                    expr: format!("{tagged:?}"),
                    message: "!expr value must be a string".to_string(),
                })?;
                evaluator.evaluate(expr, env)
            } else {
                Ok(Value::Tagged(Box::new(TaggedValue {
                    tag: tagged.tag.clone(),
                    value: evaluate_config(&tagged.value, evaluator, env)?,
                })))
            }
        }
        Value::Mapping(mapping) => {
            let mut result = serde_yaml_ng::Mapping::new();
            for (key, item) in mapping {
                result.insert(key.clone(), evaluate_config(item, evaluator, env)?);
            }
            Ok(Value::Mapping(result))
        }
        Value::Sequence(sequence) => {
            let mut result = Vec::new();
            for item in sequence {
                result.push(evaluate_config(item, evaluator, env)?);
            }
            Ok(Value::Sequence(result))
        }
        other => Ok(other.clone()),
    }
}

/// Returns an error when `value` contains any `!expr` tag (used to enforce
/// that expressions only appear in `config`/`disabled`).
pub fn reject_exprs(value: &Value, path: &str) -> Result<(), EvalError> {
    match value {
        Value::Tagged(tagged) => {
            if tagged.tag == Tag::new("expr") {
                return Err(EvalError {
                    expr: serde_yaml_ng::to_string(&tagged.value).unwrap_or_default(),
                    message: format!("!expr is not allowed in `{path}`"),
                });
            }
            reject_exprs(&tagged.value, path)
        }
        Value::Mapping(mapping) => {
            for item in mapping.values() {
                reject_exprs(item, path)?;
            }
            Ok(())
        }
        Value::Sequence(sequence) => {
            for item in sequence {
                reject_exprs(item, path)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
