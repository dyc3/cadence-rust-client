_default:
    just --list

# Regenerate protobuf code from .proto files
gen-proto:
    cargo build -p crabdance_proto

# Determinism / replay gate: run the replay harness and the in-memory driver tests.
# A failure here means a workflow no longer replays its recorded history
# deterministically (the emitted command sequence diverged).
replay-gate:
    cargo test -p crabdance_testsuite --lib replay::
    cargo test -p crabdance_workflow --lib driver::

# Run every integration test (requires live services: a Cadence server, and
# Postgres for the sqlx test). Gated behind the `integration` feature.
integration:
    cargo test -p crabdance_client --features integration -- --test-threads=1
    cargo test -p crabdance --features integration --tests -- --test-threads=1 --nocapture

# Run gRPC integration tests
test-grpc-integration:
    cargo test -p crabdance --features integration --test grpc_integration -- --test-threads=1 --nocapture

# Run ecommerce saga integration test
test-ecommerce-saga:
    cargo test -p crabdance --features integration --test ecommerce_saga_integration -- --test-threads=1 --nocapture

# Run channels and spawn integration test
test-channels-spawn:
    cargo test -p crabdance --features integration --test channels_spawn_integration -- --test-threads=1 --nocapture

# Run onboarding reminder integration test
test-onboarding-reminder:
    cargo test -p crabdance --features integration --test onboarding_reminder_integration -- --test-threads=1 --nocapture

# Run payment confirmation integration test
test-payment-confirmation:
    cargo test -p crabdance --features integration --test payment_confirmation_integration -- --test-threads=1 --nocapture

# Run child-workflow lifecycle integration test
test-child-workflow-lifecycle:
    cargo test -p crabdance --features integration --test child_workflow_lifecycle_integration -- --test-threads=1 --nocapture

# Run continue-as-new integration test
test-continue-as-new:
    cargo test -p crabdance --features integration --test continue_as_new_integration -- --test-threads=1 --nocapture

# Run activity retry-policy integration test
test-activity-retry-policy:
    cargo test -p crabdance --features integration --test activity_retry_policy_integration -- --test-threads=1 --nocapture

# Run terminate-vs-cancel integration test
test-terminate-vs-cancel:
    cargo test -p crabdance --features integration --test terminate_vs_cancel_integration -- --test-threads=1 --nocapture

# Run signal-with-start integration test
test-signal-with-start:
    cargo test -p crabdance --features integration --test signal_with_start_integration -- --test-threads=1 --nocapture

# Run live memo + search-attribute round-trip integration test (#200)
test-search-attributes-memo:
    cargo test -p crabdance --features integration --test search_attributes_memo_integration -- --test-threads=1 --nocapture

# Run smaller live scenarios: query rejection, cron, side_effect replay, get_version (#201)
test-smaller-scenarios:
    cargo test -p crabdance --features integration --test smaller_scenarios_integration -- --test-threads=1 --nocapture

# Run the live through-the-worker resources test (#202)
test-resources-sqlite:
    cargo test -p crabdance --features integration --test resources_deadpool_sqlite_integration -- --test-threads=1 --nocapture

# Run graceful worker.stop() mid-flight integration test (#203)
test-graceful-stop:
    cargo test -p crabdance --features integration --test graceful_stop_integration -- --test-threads=1 --nocapture

# Run sticky-cache eviction recovery regression test (#204)
test-sticky-cache-eviction:
    cargo test -p crabdance --features integration --test sticky_cache_eviction_integration -- --test-threads=1 --nocapture

# Run all integration tests (alias for `integration`)
test-all-integration: integration

# Run the load test tool (pass args like: just load-test worker or just load-test client --duration 60 high-throughput --target-rate 100)
load-test *args:
    cargo run --bin load_test --release -- {{ args }}
