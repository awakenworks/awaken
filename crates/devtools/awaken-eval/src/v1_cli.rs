//! CLI handlers for the unified `awaken.eval.v1` subcommands.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use awaken_eval::v1::budget::write_json_atomic;
use awaken_eval::v1::export::{export_inspect_eval_log, export_otel_events};
use awaken_eval::v1::human_review::{
    HumanReviewEntry, audit_human_reviews, generate_review_template, render_review_html,
};
use awaken_eval::v1::optimize::{PromotionGateInput, evaluate_promotion_gate};
use awaken_eval::v1::schema::{EvalObservation, EvalReport, EvalRunManifest, EvalSuite};
use awaken_eval::v1::scorer::{compare_reports, render_markdown, score_suite};
use awaken_eval::v1::seal::{freeze_sealed_suite, verify_sealed_lock};

pub(crate) fn suite_validate(args: &[String]) -> ExitCode {
    let Some((suite_path, dev_paths)) = args.split_first() else {
        eprintln!("usage: awaken-eval v1-suite-validate <suite.json> [disjoint-suite.json ...]");
        return ExitCode::from(2);
    };
    let suite = match read_json::<EvalSuite>(Path::new(suite_path)) {
        Ok(suite) => suite,
        Err(error) => {
            eprintln!("failed to read suite {suite_path}: {error}");
            return ExitCode::from(2);
        }
    };
    if let Err(error) = suite.validate() {
        eprintln!("suite validation failed: {error}");
        return ExitCode::FAILURE;
    }
    for dev_path in dev_paths {
        let other = match read_json::<EvalSuite>(Path::new(dev_path)) {
            Ok(other) => other,
            Err(error) => {
                eprintln!("failed to read comparison suite {dev_path}: {error}");
                return ExitCode::from(2);
            }
        };
        if let Err(error) = suite.check_disjoint_from(&other) {
            eprintln!("disjointness check failed: {error}");
            return ExitCode::FAILURE;
        }
    }
    let digest = match suite.digest() {
        Ok(digest) => digest,
        Err(error) => {
            eprintln!("failed to compute suite digest: {error}");
            return ExitCode::from(2);
        }
    };
    println!(
        "{}",
        serde_json::json!({
            "suite_id": suite.suite_id,
            "suite_digest": digest,
            "cases": suite.cases.len(),
            "valid": true,
        })
    );
    ExitCode::SUCCESS
}

pub(crate) fn seal_freeze(args: &[String]) -> ExitCode {
    let [
        repo_root,
        suite_path,
        lock_path,
        reviewer,
        target_csv,
        evaluator_csv,
        rest @ ..,
    ] = args
    else {
        eprintln!(
            "usage: awaken-eval v1-seal-freeze <repo-root> <suite.json> <lock.json> <reviewer> <target-paths-csv> <evaluator-paths-csv> [min-cases] [dev-suite.json ...]"
        );
        return ExitCode::from(2);
    };
    let (min_cases, dev_paths) = match rest.split_first() {
        Some((first, tail)) => match first.parse::<usize>() {
            Ok(min) => (min, tail),
            Err(error) => {
                eprintln!("invalid min-cases {first:?}: {error}");
                return ExitCode::from(2);
            }
        },
        None => (20, &[][..]),
    };
    let mut dev_suites = Vec::new();
    for path in dev_paths {
        match read_json::<EvalSuite>(Path::new(path)) {
            Ok(suite) => dev_suites.push(suite),
            Err(error) => {
                eprintln!("failed to read dev suite {path}: {error}");
                return ExitCode::from(2);
            }
        }
    }
    let target_paths = parse_csv_paths(target_csv);
    let evaluator_paths = parse_csv_paths(evaluator_csv);
    match freeze_sealed_suite(
        Path::new(repo_root),
        Path::new(suite_path),
        Path::new(lock_path),
        reviewer,
        &target_paths,
        &evaluator_paths,
        &dev_suites,
        min_cases,
    ) {
        Ok(lock) => {
            if let Ok(json) = serde_json::to_string_pretty(&lock) {
                println!("{json}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("seal freeze failed: {error}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn seal_verify(args: &[String]) -> ExitCode {
    let [repo_root, lock_path, target_csv, evaluator_csv] = args else {
        eprintln!(
            "usage: awaken-eval v1-seal-verify <repo-root> <lock.json> <target-paths-csv> <evaluator-paths-csv>"
        );
        return ExitCode::from(2);
    };
    let target_paths = parse_csv_paths(target_csv);
    let evaluator_paths = parse_csv_paths(evaluator_csv);
    match verify_sealed_lock(
        Path::new(repo_root),
        Path::new(lock_path),
        &target_paths,
        &evaluator_paths,
    ) {
        Ok((_, lock)) => {
            println!(
                "{}",
                serde_json::json!({
                    "verified": true,
                    "suite_id": lock.suite_id,
                    "suite_digest": lock.suite_digest,
                    "reviewer": lock.reviewer,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("seal verify failed: {error}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn score(args: &[String]) -> ExitCode {
    if args.len() < 3 {
        eprintln!(
            "usage: awaken-eval v1-score <suite.json> <manifest.json> <observations.jsonl> [--report-json <path>] [--report-md <path>] [--export-otel <path>] [--export-inspect <path>]"
        );
        return ExitCode::from(2);
    }
    let suite = match read_json::<EvalSuite>(Path::new(&args[0])) {
        Ok(suite) => suite,
        Err(error) => {
            eprintln!("failed to load suite {}: {error}", args[0]);
            return ExitCode::from(2);
        }
    };
    let manifest = match read_json::<EvalRunManifest>(Path::new(&args[1])) {
        Ok(manifest) => manifest,
        Err(error) => {
            eprintln!("failed to load manifest {}: {error}", args[1]);
            return ExitCode::from(2);
        }
    };
    let observations = match read_jsonl::<EvalObservation>(Path::new(&args[2])) {
        Ok(obs) => obs,
        Err(error) => {
            eprintln!("failed to load observations {}: {error}", args[2]);
            return ExitCode::from(2);
        }
    };
    let report = match score_suite(&suite, &manifest, &observations) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("scoring failed: {error}");
            return ExitCode::FAILURE;
        }
    };

    let mut report_json_out = None;
    let mut report_md_out = None;
    let mut otel_out = None;
    let mut inspect_out = None;
    let mut idx = 3;
    while idx < args.len() {
        match args[idx].as_str() {
            "--report-json" if idx + 1 < args.len() => {
                report_json_out = Some(PathBuf::from(&args[idx + 1]));
                idx += 2;
            }
            "--report-md" if idx + 1 < args.len() => {
                report_md_out = Some(PathBuf::from(&args[idx + 1]));
                idx += 2;
            }
            "--export-otel" if idx + 1 < args.len() => {
                otel_out = Some(PathBuf::from(&args[idx + 1]));
                idx += 2;
            }
            "--export-inspect" if idx + 1 < args.len() => {
                inspect_out = Some(PathBuf::from(&args[idx + 1]));
                idx += 2;
            }
            other => {
                eprintln!("unknown or incomplete option: {other}");
                return ExitCode::from(2);
            }
        }
    }

    if let Some(path) = report_json_out
        && let Err(error) = write_json_atomic(&path, &report)
    {
        eprintln!("failed to write report JSON: {error}");
        return ExitCode::from(2);
    }
    if let Some(path) = report_md_out {
        let md = render_markdown(&report);
        if let Err(error) = std::fs::write(&path, md) {
            eprintln!("failed to write report Markdown: {error}");
            return ExitCode::from(2);
        }
    }
    if let Some(path) = otel_out {
        let payload = export_otel_events(&report.manifest, &observations, &report);
        if let Err(error) = write_json_atomic(&path, &payload) {
            eprintln!("failed to write OTel export: {error}");
            return ExitCode::from(2);
        }
    }
    if let Some(path) = inspect_out {
        let payload = export_inspect_eval_log(&suite, &report.manifest, &observations, &report);
        if let Err(error) = write_json_atomic(&path, &payload) {
            eprintln!("failed to write Inspect EvalLog export: {error}");
            return ExitCode::from(2);
        }
    }

    match serde_json::to_string_pretty(&report) {
        Ok(json) => println!("{json}"),
        Err(error) => {
            eprintln!("failed to serialize report: {error}");
            return ExitCode::from(2);
        }
    }
    if report.gate_verdict == awaken_eval::v1::schema::GateVerdict::Pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub(crate) fn compare(args: &[String]) -> ExitCode {
    let [baseline_path, candidate_path] = args else {
        eprintln!("usage: awaken-eval v1-compare <baseline-report.json> <candidate-report.json>");
        return ExitCode::from(2);
    };
    let baseline = match read_json::<EvalReport>(Path::new(baseline_path)) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("failed to read baseline report: {error}");
            return ExitCode::from(2);
        }
    };
    let candidate = match read_json::<EvalReport>(Path::new(candidate_path)) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("failed to read candidate report: {error}");
            return ExitCode::from(2);
        }
    };
    match compare_reports(&baseline, &candidate) {
        Ok(comparison) => {
            if let Ok(json) = serde_json::to_string_pretty(&comparison) {
                println!("{json}");
            }
            if comparison.candidate_eligible {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("comparison rejected: {error}");
            ExitCode::from(2)
        }
    }
}

pub(crate) fn human_template(args: &[String]) -> ExitCode {
    let [obs_path, reviewer, campaign_sha256, out_path] = args else {
        eprintln!(
            "usage: awaken-eval v1-human-template <observations.jsonl> <reviewer> <campaign-sha256> <out.jsonl>"
        );
        return ExitCode::from(2);
    };
    let observations = match read_jsonl::<EvalObservation>(Path::new(obs_path)) {
        Ok(obs) => obs,
        Err(error) => {
            eprintln!("failed to load observations: {error}");
            return ExitCode::from(2);
        }
    };
    let entries = generate_review_template(
        &observations,
        reviewer,
        campaign_sha256,
        &["factual", "fidelity", "clarity", "safety"],
    );
    let mut buf = String::new();
    for entry in &entries {
        match serde_json::to_string(entry) {
            Ok(line) => {
                buf.push_str(&line);
                buf.push('\n');
            }
            Err(error) => {
                eprintln!("failed to serialize review template entry: {error}");
                return ExitCode::from(2);
            }
        }
    }
    if let Err(error) = std::fs::write(out_path, buf) {
        eprintln!("failed to write template {out_path}: {error}");
        return ExitCode::from(2);
    }
    println!(
        "{}",
        serde_json::json!({ "output": out_path, "items": entries.len() })
    );
    ExitCode::SUCCESS
}

pub(crate) fn human_audit(args: &[String]) -> ExitCode {
    let [
        obs_path,
        review_a_path,
        review_b_path,
        campaign_sha256,
        rest @ ..,
    ] = args
    else {
        eprintln!(
            "usage: awaken-eval v1-human-audit <observations.jsonl> <review-a.jsonl> <review-b.jsonl> <campaign-sha256> [out.json]"
        );
        return ExitCode::from(2);
    };
    let observations = match read_jsonl::<EvalObservation>(Path::new(obs_path)) {
        Ok(obs) => obs,
        Err(error) => {
            eprintln!("failed to load observations: {error}");
            return ExitCode::from(2);
        }
    };
    let review_a = match read_jsonl::<HumanReviewEntry>(Path::new(review_a_path)) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("failed to load review A: {error}");
            return ExitCode::from(2);
        }
    };
    let review_b = match read_jsonl::<HumanReviewEntry>(Path::new(review_b_path)) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("failed to load review B: {error}");
            return ExitCode::from(2);
        }
    };
    let audit = audit_human_reviews(&observations, &review_a, &review_b, campaign_sha256);
    if let Some(out_path) = rest.first()
        && let Err(error) = write_json_atomic(Path::new(out_path), &audit)
    {
        eprintln!("failed to write human audit: {error}");
        return ExitCode::from(2);
    }
    if let Ok(json) = serde_json::to_string_pretty(&audit) {
        println!("{json}");
    }
    if audit.human_quality_pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub(crate) fn review_html(args: &[String]) -> ExitCode {
    let [suite_path, obs_path, report_path, out_path] = args else {
        eprintln!(
            "usage: awaken-eval v1-review-html <suite.json> <observations.jsonl> <report.json> <out.html>"
        );
        return ExitCode::from(2);
    };
    let suite = match read_json::<EvalSuite>(Path::new(suite_path)) {
        Ok(suite) => suite,
        Err(error) => {
            eprintln!("failed to load suite: {error}");
            return ExitCode::from(2);
        }
    };
    let observations = match read_jsonl::<EvalObservation>(Path::new(obs_path)) {
        Ok(obs) => obs,
        Err(error) => {
            eprintln!("failed to load observations: {error}");
            return ExitCode::from(2);
        }
    };
    let report = match read_json::<EvalReport>(Path::new(report_path)) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("failed to load report: {error}");
            return ExitCode::from(2);
        }
    };
    let html = render_review_html(&suite, &observations, &report);
    if let Err(error) = std::fs::write(out_path, html) {
        eprintln!("failed to write HTML review page: {error}");
        return ExitCode::from(2);
    }
    println!("{}", serde_json::json!({ "output": out_path }));
    ExitCode::SUCCESS
}

/// `awaken-eval v1-promote-check <promotion-input.json>`
pub(crate) fn promote_check(args: &[String]) -> ExitCode {
    let [input_path] = args else {
        eprintln!("usage: awaken-eval v1-promote-check <promotion-input.json>");
        return ExitCode::from(2);
    };
    let input = match read_json::<PromotionGateInput>(Path::new(input_path)) {
        Ok(input) => input,
        Err(error) => {
            eprintln!("failed to load promotion input: {error}");
            return ExitCode::from(2);
        }
    };
    let decision = evaluate_promotion_gate(&input);
    println!("{}", serde_json::to_string_pretty(&decision).unwrap());
    if decision.eligible_for_promotion {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn parse_csv_paths(csv: &str) -> Vec<PathBuf> {
    csv.split(',')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let raw = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    serde_json::from_str(&raw).map_err(|error| error.to_string())
}

fn read_jsonl<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>, String> {
    let raw = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        return serde_json::from_str(trimmed).map_err(|error| error.to_string());
    }
    let mut items = Vec::new();
    for (line_no, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item = serde_json::from_str(trimmed)
            .map_err(|error| format!("line {}: {error}", line_no + 1))?;
        items.push(item);
    }
    Ok(items)
}
