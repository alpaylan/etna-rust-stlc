use stlc::spec;
use stlc::strategies::bespoke::ExprOpt;

use hegel::{HealthCheck, Hegel, Settings};
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestRng, TestRunner};
use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::time::{Duration, Instant};

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "panic without message".to_string()
    }
}

fn emit_result(
    status: &str,
    tests: u64,
    discards: u64,
    counterexample: Option<String>,
    error: Option<String>,
    started: Instant,
) {
    let elapsed = format!("{}ns", started.elapsed().as_nanos());
    let result = serde_json::json!({
        "counterexample": counterexample,
        "discards": discards,
        "error": error,
        "execution_time": null,
        "generation_time": null,
        "shrinking_time": null,
        "status": status,
        "tests": tests,
        "time": elapsed,
    });
    println!("{}", result);
}

fn run_hegel(property: &str, seed: Option<u64>) {
    use std::cell::{Cell, RefCell};

    let started = Instant::now();
    let draws = Cell::new(0_u64);
    let discards = Cell::new(0_u64);
    let failing_sample = RefCell::new(None::<String>);

    let num_tests = 200_000_000;
    let settings = Settings::new()
        .seed(seed)
        .test_cases(num_tests)
        .suppress_health_check([HealthCheck::FilterTooMuch]);

    let previous_hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        Hegel::new(|tc| {
            draws.set(draws.get().saturating_add(1));
            let Some((sample, result)) = stlc::strategies::hegel::draw_case(property, &tc) else {
                panic!("Unknown property: {}", property);
            };
            match result {
                Some(true) => {}
                Some(false) => {
                    failing_sample.replace(Some(sample));
                    panic!("Property failed: {}", property)
                }
                None => {
                    discards.set(discards.get().saturating_add(1));
                    tc.assume(false)
                }
            }
        })
        .settings(settings)
        .run();
    }));
    panic::set_hook(previous_hook);

    match outcome {
        Ok(()) => emit_result("passed", draws.get(), discards.get(), None, None, started),
        Err(payload) => {
            let msg = panic_message(payload);
            let failed = msg.contains("Property failed") || msg.contains("Property test failed");
            if failed {
                let counterexample = failing_sample.borrow_mut().take().or(Some(msg));
                emit_result(
                    "failed",
                    draws.get(),
                    discards.get(),
                    counterexample,
                    None,
                    started,
                );
            } else {
                emit_result("aborted", draws.get(), discards.get(), None, Some(msg), started);
            }
        }
    }
}

fn run_proptest(property: &str, seed: Option<u64>) {
    let started = Instant::now();
    let Some(strategy) = stlc::strategies::proptest::strategy_for(property) else {
        emit_result(
            "aborted",
            0,
            0,
            None,
            Some(format!("Unknown property: {}", property)),
            started,
        );
        return;
    };

    let num_tests = 200_000_000_u32;
    let config = Config {
        cases: num_tests,
        max_global_rejects: num_tests.saturating_mul(20),
        ..Config::default()
    };
    let mut runner = match seed {
        Some(seed) => {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&seed.to_le_bytes());
            TestRunner::new_with_rng(config, TestRng::from_seed(RngAlgorithm::ChaCha, &bytes))
        }
        None => TestRunner::new(config),
    };
    let tests = std::cell::Cell::new(0_u64);
    let discards = std::cell::Cell::new(0_u64);

    // The last failing case proptest tries is the shrunk one; keep its
    // s-expression so the counterexample can be replayed (`*-serialized`).
    let failing_sample = std::cell::RefCell::new(None::<String>);
    let result = runner.run(&strategy, |(sample, outcome)| match outcome {
        Some(true) => {
            tests.set(tests.get().saturating_add(1));
            Ok(())
        }
        Some(false) => {
            failing_sample.replace(Some(sample));
            Err(TestCaseError::fail(format!(
            "Property failed: {}",
            property
            )))
        }
        None => {
            tests.set(tests.get().saturating_add(1));
            discards.set(discards.get().saturating_add(1));
            Err(TestCaseError::reject("discarded by property"))
        }
    });

    match result {
        Ok(()) => emit_result("passed", tests.get(), discards.get(), None, None, started),
        Err(err) => {
            let msg = err.to_string();
            let aborted = msg.to_ascii_lowercase().contains("reject");
            if aborted {
                emit_result("aborted", tests.get(), discards.get(), None, Some(msg), started);
            } else {
                let counterexample = failing_sample.borrow_mut().take().or(Some(msg));
                emit_result("failed", tests.get(), discards.get(), counterexample, None, started);
            }
        }
    }
}

fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() < 3 {
        eprintln!("Usage: {} <tool> <property> [--seed N]", args[0]);
        eprintln!("Available tools: quickcheck, hegel, proptest");
        eprintln!("Available properties: SinglePreserve, MultiPreserve");
        return;
    }
    let tool = args[1].as_str();
    let property = args[2].as_str();
    // `--seed N`: etna passes each trial a reproducible seed as `${seed}`.
    let seed = match args.iter().position(|a| a == "--seed") {
        None => None,
        Some(i) => match args.get(i + 1).map(|s| s.parse::<u64>()) {
            Some(Ok(seed)) => Some(seed),
            _ => {
                eprintln!("--seed needs a non-negative integer");
                std::process::exit(2);
            }
        },
    };

    let num_tests = 200_000_000;
    let qc = match seed {
        Some(seed) => quickcheck::QuickCheck::from_seed(seed),
        None => quickcheck::QuickCheck::new(),
    };
    let mut qc = qc
        .tests(num_tests)
        .max_tests(num_tests * 2)
        .max_time(Duration::from_secs(60 * 60));

    match tool {
        "quickcheck" => {
            let result = match property {
                "SinglePreserve" => {
                    qc.quicktest(spec::prop_single_preserve as fn(ExprOpt) -> Option<bool>)
                }
                "MultiPreserve" => {
                    qc.quicktest(spec::prop_multi_preserve as fn(ExprOpt) -> Option<bool>)
                }
                _ => panic!("Unknown property: {}", property),
            };
            result.print_status();
        }
        "hegel" => run_hegel(property, seed),
        "proptest" => run_proptest(property, seed),
        _ => panic!("Unknown tool: {}", tool),
    }
}
