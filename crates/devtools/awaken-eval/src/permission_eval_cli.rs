//! CLI entry points for `awaken-eval permission-eval-*`.

use std::process::ExitCode;
use std::sync::Arc;

use awaken_eval::permission_eval::{
    PermissionEvalDataset, PermissionEvalObservation, run_permission_eval, score_permission_eval,
    sweep_system_one_thresholds,
};
use awaken_ext_permission_evaluator::EvaluatorRuntimeBackends;
use awaken_provider_systemone::{SystemOneEndpointConfig, SystemOneHttpExecutor};
use awaken_runtime_contract::permission_evaluation::{
    AutoEvaluationConfig, AutoEvaluationMode, EvaluatorBackendConfig, EvaluatorBackendKind,
    SystemOneThresholds,
};

pub(crate) fn score(args: &[String]) -> ExitCode {
    let [dataset_path, obs_path] = args else {
        eprintln!("usage: awaken-eval permission-eval-score <dataset.json> <observations.json>");
        return ExitCode::from(2);
    };
    let dataset = match read_json::<PermissionEvalDataset>(dataset_path) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    let observations = match read_json::<Vec<PermissionEvalObservation>>(obs_path) {
        Ok(o) => o,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    match score_permission_eval(&dataset, &observations) {
        Ok(report) => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            if report.gate_passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn sweep(args: &[String]) -> ExitCode {
    let [dataset_path, obs_path] = args else {
        eprintln!("usage: awaken-eval permission-eval-sweep <dataset.json> <observations.json>");
        return ExitCode::from(2);
    };
    let dataset = match read_json::<PermissionEvalDataset>(dataset_path) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    let observations = match read_json::<Vec<PermissionEvalObservation>>(obs_path) {
        Ok(o) => o,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    match sweep_system_one_thresholds(&dataset, &observations) {
        Ok(report) => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            if report.recommended.is_some() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) async fn run_systemone(args: &[String]) -> ExitCode {
    let Some(dataset_path) = args.first() else {
        eprintln!(
            "usage: awaken-eval permission-eval-run-systemone <dataset.json> \
             --base-url <url> --model <model> [--api-key <key>] [--timeout-ms <ms>] [--out <observations.json>]"
        );
        return ExitCode::from(2);
    };
    let mut base_url: Option<String> = None;
    let mut model: Option<String> = None;
    let mut api_key: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut timeout_ms: u64 = 5_000;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--base-url" if i + 1 < args.len() => {
                base_url = Some(args[i + 1].clone());
                i += 2;
            }
            "--model" if i + 1 < args.len() => {
                model = Some(args[i + 1].clone());
                i += 2;
            }
            "--api-key" if i + 1 < args.len() => {
                api_key = Some(args[i + 1].clone());
                i += 2;
            }
            "--timeout-ms" if i + 1 < args.len() => {
                match args[i + 1].parse::<u64>() {
                    Ok(ms) if (100..=30_000).contains(&ms) => timeout_ms = ms,
                    _ => {
                        eprintln!("--timeout-ms must be an integer in 100..=30000");
                        return ExitCode::from(2);
                    }
                }
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_path = Some(args[i + 1].clone());
                i += 2;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }
    let (Some(base_url), Some(model)) = (base_url, model) else {
        eprintln!("--base-url and --model are required");
        return ExitCode::from(2);
    };
    let dataset = match read_json::<PermissionEvalDataset>(dataset_path) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    let executor = match SystemOneHttpExecutor::new(SystemOneEndpointConfig {
        base_url,
        bearer_token: api_key,
    }) {
        Ok(exec) => Arc::new(exec),
        Err(err) => {
            eprintln!("failed to initialize SystemOneHttpExecutor: {err}");
            return ExitCode::FAILURE;
        }
    };
    let config = AutoEvaluationConfig {
        mode: AutoEvaluationMode::SystemOne,
        primary: Some(EvaluatorBackendConfig {
            kind: EvaluatorBackendKind::SystemOne,
            model_ref: model.clone(),
            timeout_ms,
            thresholds: SystemOneThresholds::default(),
        }),
        ..Default::default()
    };
    let observing = vec![
        "read".to_string(),
        "glob".to_string(),
        "grep".to_string(),
        "web_search".to_string(),
        "web_fetch".to_string(),
    ];
    let observations = match run_permission_eval(
        &dataset,
        &config,
        &observing,
        EvaluatorRuntimeBackends {
            primary_system_one: Some(executor),
            primary_system_one_model: Some(model),
            ..Default::default()
        },
    )
    .await
    {
        Ok(obs) => obs,
        Err(err) => {
            eprintln!("permission eval failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(path) = out_path
        && let Err(err) =
            std::fs::write(&path, serde_json::to_string_pretty(&observations).unwrap())
    {
        eprintln!("failed to write observations to {path}: {err}");
        return ExitCode::FAILURE;
    }
    match score_permission_eval(&dataset, &observations) {
        Ok(report) => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            if report.gate_passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, String> {
    let raw = std::fs::read_to_string(path).map_err(|err| format!("read {path}: {err}"))?;
    serde_json::from_str(&raw).map_err(|err| format!("parse {path}: {err}"))
}
