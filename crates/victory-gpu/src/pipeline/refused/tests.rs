use std::sync::{Arc, OnceLock};

use super::*;

fn synthetic_shader(stage: &'static str, hash: &str) -> Arc<Shader> {
    Arc::new(Shader {
        stage,
        hash: hash.to_owned(),
        container: hash.as_bytes().to_vec(),
        ambient: None,
        mirror: None,
        translated: OnceLock::new(),
        masked: false,
        masked_twin: OnceLock::new(),
    })
}

#[test]
fn deferred_compile_is_not_recorded_and_does_not_invoke_retry() {
    crate::memguard::take_deferred();
    let shaders = [synthetic_shader("compute", "synthetic_deferred_refused_01")];
    forget_for_test(&shaders);
    let retried_before = seen(|s| s.retried);

    crate::memguard::refuse_compile("synthetic-deferred", crate::memguard::Verdict::Commit, None);
    assert!(crate::memguard::deferred());

    // A queued build (with its own failure flag) is put off, not refused.
    let mut driver_oom = false;
    assert!(failed("compute", &shaders, &crate::memguard::refusal(), &[], Some(&mut driver_oom)));
    assert!(!recorded(&shaders), "deferred compile must not be recorded as refused");
    assert!(crate::memguard::deferred(), "deferred flag must remain set for make.rs");

    let mut create_called = false;
    let retried_pso = retry_if(true, &shaders, &[], || {
        create_called = true;
        Err(crate::memguard::refusal())
    });
    assert!(retried_pso.is_none());
    assert!(!create_called, "retry closure must not bypass compilemem when deferred");
    assert_eq!(seen(|s| s.retried), retried_before);
    assert!(crate::memguard::deferred(), "deferred flag must still be set after skipped retry");
    assert!(crate::memguard::take_deferred(), "make.rs observes and consumes deferred");
    assert!(!crate::memguard::deferred());
}

#[test]
fn non_deferred_failure_is_recorded_and_retry_runs_when_enabled() {
    crate::memguard::take_deferred();
    let shaders = [synthetic_shader("compute", "synthetic_real_refused_01")];
    forget_for_test(&shaders);
    let retried_before = seen(|s| s.retried);

    assert!(!failed("compute", &shaders, &crate::memguard::refusal(), &[], None));
    assert!(recorded(&shaders), "non-deferred failure must be recorded");

    let mut create_called = false;
    let retried_pso = retry_if(true, &shaders, &[], || {
        create_called = true;
        Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
    });
    assert!(retried_pso.is_none());
    assert!(create_called, "retry closure runs when enabled and not deferred");
    assert_eq!(seen(|s| s.retried), retried_before + 1);
    assert!(!crate::memguard::deferred());

    forget_for_test(&shaders);
}
