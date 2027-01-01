//! Dual-runtime Tokio test expansion (`dual_runtime_test!`).
//!
//! SQLite lifecycle, WAL settlement, and async drop-teardown bugs frequently
//! manifest on ONLY one Tokio scheduler flavor (`current_thread` vs
//! `multi_thread`). Wrapping an async test in [`crate::dual_runtime_test!`]
//! generates both `<name>_current_thread` and `<name>_multi_thread` from one
//! shared body so both runtime flavors stay permanently covered.

/// Expand one async test definition into BOTH:
/// - `#[tokio::test]` (`<name>_current_thread`), and
/// - `#[tokio::test(flavor = "multi_thread", worker_threads = 2)]` (`<name>_multi_thread`).
///
/// Supports optional outer attributes such as `#[cfg(unix)]`, doc comments,
/// `#[ignore]`, `#[should_panic]`, and `#[allow(...)]` / `#[expect(...)]`.
/// An optional `#[tokio::test]` or `#[tokio::test(...)]` marker attribute is
/// accepted and stripped before expansion so existing inventory-tracked tests
/// can be wrapped in place without losing their source-level test anchor.
#[macro_export]
macro_rules! dual_runtime_test {
    ($($tokens:tt)*) => {
        $crate::__dual_runtime_test_impl! {
            @parse
            body_attrs: []
            test_attrs: []
            rest: [ $($tokens)* ]
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dual_runtime_test_impl {
    // Strip an optional `#[tokio::test]` or `#[tokio::test(...)]` marker.
    (
        @parse
        body_attrs: [ $($body_attrs:tt)* ]
        test_attrs: [ $($test_attrs:tt)* ]
        rest: [ #[tokio::test $(($($args:tt)*))?] $($rest:tt)* ]
    ) => {
        $crate::__dual_runtime_test_impl! {
            @parse
            body_attrs: [ $($body_attrs)* ]
            test_attrs: [ $($test_attrs)* ]
            rest: [ $($rest)* ]
        }
    };
    // `#[cfg(...)]` applies to BOTH the shared body and both generated tests.
    (
        @parse
        body_attrs: [ $($body_attrs:tt)* ]
        test_attrs: [ $($test_attrs:tt)* ]
        rest: [ #[cfg($($cfg:tt)*)] $($rest:tt)* ]
    ) => {
        $crate::__dual_runtime_test_impl! {
            @parse
            body_attrs: [ $($body_attrs)* #[cfg($($cfg)*)] ]
            test_attrs: [ $($test_attrs)* #[cfg($($cfg)*)] ]
            rest: [ $($rest)* ]
        }
    };
    // `#[ignore]` / `#[ignore = "..."]` applies ONLY to the generated tests.
    (
        @parse
        body_attrs: [ $($body_attrs:tt)* ]
        test_attrs: [ $($test_attrs:tt)* ]
        rest: [ #[ignore $(= $reason:expr)?] $($rest:tt)* ]
    ) => {
        $crate::__dual_runtime_test_impl! {
            @parse
            body_attrs: [ $($body_attrs)* ]
            test_attrs: [ $($test_attrs)* #[ignore $(= $reason)?] ]
            rest: [ $($rest)* ]
        }
    };
    // `#[should_panic]` / `#[should_panic(...)]` applies ONLY to the generated tests.
    (
        @parse
        body_attrs: [ $($body_attrs:tt)* ]
        test_attrs: [ $($test_attrs:tt)* ]
        rest: [ #[should_panic $(($($sp:tt)*))?] $($rest:tt)* ]
    ) => {
        $crate::__dual_runtime_test_impl! {
            @parse
            body_attrs: [ $($body_attrs)* ]
            test_attrs: [ $($test_attrs)* #[should_panic $(($($sp)*))?] ]
            rest: [ $($rest)* ]
        }
    };
    // Doc comments apply to the generated tests.
    (
        @parse
        body_attrs: [ $($body_attrs:tt)* ]
        test_attrs: [ $($test_attrs:tt)* ]
        rest: [ #[doc = $doc:expr] $($rest:tt)* ]
    ) => {
        $crate::__dual_runtime_test_impl! {
            @parse
            body_attrs: [ $($body_attrs)* ]
            test_attrs: [ $($test_attrs)* #[doc = $doc] ]
            rest: [ $($rest)* ]
        }
    };
    // Other outer attributes (e.g. `#[allow(...)]`, `#[expect(...)]`) apply to the shared body.
    (
        @parse
        body_attrs: [ $($body_attrs:tt)* ]
        test_attrs: [ $($test_attrs:tt)* ]
        rest: [ #[$attr:meta] $($rest:tt)* ]
    ) => {
        $crate::__dual_runtime_test_impl! {
            @parse
            body_attrs: [ $($body_attrs)* #[$attr] ]
            test_attrs: [ $($test_attrs)* ]
            rest: [ $($rest)* ]
        }
    };
    // Terminal arm: emit the shared async body once + both runtime flavor tests.
    (
        @parse
        body_attrs: [ $(#[$body_attr:meta])* ]
        test_attrs: [ $(#[$test_attr:meta])* ]
        rest: [ async fn $name:ident() $(-> $ret:ty)? $body:block ]
    ) => {
        $crate::__private::pastey::paste! {
            $(#[$body_attr])*
            async fn [<__dual_runtime_body_ $name>]() $(-> $ret)? $body

            $(#[$test_attr])*
            #[tokio::test]
            async fn [<$name _current_thread>]() $(-> $ret)? {
                [<__dual_runtime_body_ $name>]().await
            }

            $(#[$test_attr])*
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn [<$name _multi_thread>]() $(-> $ret)? {
                [<__dual_runtime_body_ $name>]().await
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use tokio::runtime::{Handle, RuntimeFlavor};

    fn assert_flavor_matches_generated_variant() {
        let flavor = Handle::current().runtime_flavor();
        let thread_name = std::thread::current()
            .name()
            .expect("libtest sets the test thread name")
            .to_owned();
        if thread_name.ends_with("_current_thread") {
            assert_eq!(
                flavor,
                RuntimeFlavor::CurrentThread,
                "current_thread variant must execute on RuntimeFlavor::CurrentThread"
            );
        } else if thread_name.ends_with("_multi_thread") {
            assert_eq!(
                flavor,
                RuntimeFlavor::MultiThread,
                "multi_thread variant must execute on RuntimeFlavor::MultiThread"
            );
        } else {
            panic!("unexpected generated dual_runtime_test thread name: {thread_name}");
        }
    }

    crate::dual_runtime_test! {
        async fn dual_runtime_test_executes_under_exact_runtime_flavor() {
            assert_flavor_matches_generated_variant();
            // Verify async task scheduling works under both flavors.
            let observed = tokio::spawn(async { Handle::current().runtime_flavor() })
                .await
                .expect("spawned task succeeds");
            assert_eq!(observed, Handle::current().runtime_flavor());
        }
    }

    crate::dual_runtime_test! {
        /// Preserves doc comments, cfg gates, and an optional `#[tokio::test]` marker.
        #[cfg(any(unix, windows))]
        #[tokio::test]
        async fn dual_runtime_test_supports_cfg_and_marker_attributes() {
            assert_flavor_matches_generated_variant();
        }
    }
}
