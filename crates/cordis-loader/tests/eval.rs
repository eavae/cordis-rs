//! Minijinja config expressions.

use std::collections::HashMap;
use std::sync::Arc;

use cordis_core::{Context, Effect, FiberState};
use cordis_loader::{
    ConfigEvaluator, EntryOptions, EvalEnv, EvalError, Loader, MinijinjaEvaluator, evaluate_config,
    reject_exprs,
};
use serde_yaml_ng::Value;

fn env(entries: &[(&str, &str)]) -> EvalEnv {
    EvalEnv {
        platform: "darwin".to_string(),
        base_url: "https://example.com".to_string(),
        env_vars: entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<HashMap<_, _>>(),
    }
}

fn eval_str(expr: &str, env: &EvalEnv) -> String {
    let evaluator = MinijinjaEvaluator::default();
    evaluator.evaluate(expr, env).unwrap().as_str().map_or_else(
        || {
            serde_yaml_ng::to_string(&evaluator.evaluate(expr, env).unwrap())
                .unwrap()
                .trim()
                .to_string()
        },
        String::from,
    )
}

#[test]
fn env_var_present_and_missing() {
    let with_var = env(&[("DEMO_GREETING", "hello")]);
    assert_eq!(
        eval_str("env(\"DEMO_GREETING\") or \"Hello\"", &with_var),
        "hello"
    );
    let without_var = env(&[]);
    assert_eq!(
        eval_str("env(\"DEMO_GREETING\") or \"Hello\"", &without_var),
        "Hello"
    );
}

#[test]
fn platform_and_base_url_functions() {
    let current = env(&[]);
    assert_eq!(eval_str("platform() == \"win32\"", &current), "false");
    let win = env(&[]);
    let _ = &win;
    let mut win_env = env(&[]);
    win_env.platform = "win32".to_string();
    assert_eq!(eval_str("platform() == \"win32\"", &win_env), "true");
    assert_eq!(
        eval_str("base_url() ~ \"/data\"", &current),
        "https://example.com/data"
    );
}

#[test]
fn evaluate_config_recursively() {
    let yaml = r#"
greeting: !expr env("DEMO_GREETING") or "Hello"
port: !expr env("PORT")|int
dir: !expr base_url() ~ "/data"
"#;
    let value: Value = serde_yaml_ng::from_str(yaml).unwrap();
    let evaluated = evaluate_config(
        &value,
        &MinijinjaEvaluator::default(),
        &env(&[("DEMO_GREETING", "hi"), ("PORT", "8080")]),
    )
    .unwrap();
    assert_eq!(evaluated["greeting"].as_str(), Some("hi"));
    assert_eq!(evaluated["port"].as_i64(), Some(8080));
    assert_eq!(evaluated["dir"].as_str(), Some("https://example.com/data"));
}

#[test]
fn reject_exprs_in_forbidden_fields() {
    let yaml = r#"
id: !expr env("ID")
"#;
    let value: Value = serde_yaml_ng::from_str(yaml).unwrap();
    let error = reject_exprs(&value, "id").unwrap_err();
    assert!(
        error.message.contains("!expr is not allowed in `id`"),
        "{error}"
    );

    let yaml = "name: plain";
    let value: Value = serde_yaml_ng::from_str(yaml).unwrap();
    assert!(reject_exprs(&value, "name").is_ok());
}

#[test]
fn expr_round_trips_through_yaml() {
    let yaml = "greeting: !expr env(\"DEMO_GREETING\") or \"Hello\"\n";
    let value: Value = serde_yaml_ng::from_str(yaml).unwrap();
    let dumped = serde_yaml_ng::to_string(&value).unwrap();
    assert!(dumped.contains("!expr"), "{dumped}");
    assert!(dumped.contains("env(\"DEMO_GREETING\")"), "{dumped}");
}

#[test]
fn evaluation_errors_have_context() {
    let error = MinijinjaEvaluator::default()
        .evaluate("env(\"UNKNOWN\") |nosuchfilter", &env(&[]))
        .unwrap_err();
    assert!(error.message.contains("nosuchfilter"), "{error}");

    let error = MinijinjaEvaluator::default()
        .evaluate("unknown_function()", &env(&[]))
        .unwrap_err();
    assert!(error.message.contains("unknown_function"), "{error}");
}

#[test]
fn int_filter_and_bool_coercion() {
    let evaluator = MinijinjaEvaluator::default();
    assert_eq!(
        evaluator
            .evaluate("env(\"PORT\")|int", &env(&[("PORT", "80")]))
            .unwrap()
            .as_i64(),
        Some(80)
    );
    assert_eq!(
        evaluator
            .evaluate("\"\" or \"fallback\"", &env(&[]))
            .unwrap()
            .as_str(),
        Some("fallback")
    );
}

/// `with_function` appends a custom `!expr` function without touching the
/// built-ins.
#[test]
fn custom_functions_register_on_the_evaluator() {
    let evaluator = MinijinjaEvaluator::default().with_function(Arc::new(
        |environment: &mut minijinja::Environment, eval: &EvalEnv| {
            let greeting = eval
                .env_vars
                .get("GREETING")
                .cloned()
                .unwrap_or_else(|| "hi".to_string());
            environment.add_function("greeting", move || greeting.clone());
        },
    ));
    let eval = env(&[("GREETING", "hello")]);
    assert_eq!(
        evaluator.evaluate("greeting()", &eval).unwrap().as_str(),
        Some("hello"),
        "custom function must be callable"
    );
    assert_eq!(
        evaluator
            .evaluate("env(\"GREETING\")", &eval)
            .unwrap()
            .as_str(),
        Some("hello"),
        "built-ins must stay registered"
    );
}

/// A custom `ConfigEvaluator` injected into the tree replaces the default
/// `!expr` handling for entry configs.
#[tokio::test(flavor = "current_thread")]
async fn injected_evaluator_drives_entry_config() {
    struct FixedEvaluator;

    impl ConfigEvaluator for FixedEvaluator {
        fn evaluate(&self, _expr: &str, _env: &EvalEnv) -> Result<Value, EvalError> {
            Ok(Value::String("fixed".to_string()))
        }
    }

    let root = Context::new();
    let loader = Loader::new(&root);
    loader.set_config_evaluator(Arc::new(FixedEvaluator));

    let captured = Arc::new(parking_lot::Mutex::new(None));
    let captured_for_apply = captured.clone();
    loader.mock(
        "fixed-plugin",
        Arc::new(move |_ctx: &Context, config| {
            *captured_for_apply.lock() = config.downcast_ref::<Value>().cloned();
            Effect::None
        }),
    );

    let options = EntryOptions {
        id: String::new(),
        name: "fixed-plugin".to_string(),
        config: Some(serde_yaml_ng::from_str("value: !expr env(\"X\")").unwrap()),
        group: None,
        disabled: None,
        inject: None,
        isolate: None,
        intercept: None,
        extra: HashMap::new(),
    };
    let tree = loader.tree_handle();
    let entry = tree.create(options, None, 0).await;
    tree.await_tree().await;
    let fiber = entry.fiber.lock().clone().expect("fiber created");
    assert_eq!(fiber.state(), FiberState::Active);
    let mut expected = serde_yaml_ng::Mapping::new();
    expected.insert(
        Value::String("value".to_string()),
        Value::String("fixed".to_string()),
    );
    assert_eq!(
        captured.lock().clone(),
        Some(Value::Mapping(expected)),
        "entry config must be evaluated by the injected evaluator"
    );
}
