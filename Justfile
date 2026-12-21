default: check

build:
    cargo build

run:
    cargo run

test:
    cargo test

# Fast, hermetic checks intended for local development and pull requests.
test-fast:
    cargo test --lib --test server_unit_test --test settings_unit_test

# Browser coverage currently provisions a browser and reaches an external service.
test-browser:
    cargo test --features browser-tests --test playwright_test

test-integration:
    # Run integration tests specifically
    cargo test --features browser-tests --test playwright_test

clean:
    cargo clean

fmt:
    cargo fmt

clippy:
    # The browser driver is needed at test runtime, not when linting.
    cargo clippy --all-targets --all-features --features playwright/only-for-docs-rs -- -W clippy::all -W clippy::pedantic

# Lint the shipped application without provisioning the optional browser test driver.
clippy-fast:
    cargo clippy --lib --bins -- -W clippy::all -W clippy::pedantic

check:
    just fmt
    just clippy
    just test

# Read-only quality gate: suitable for CI and safe to run before opening a PR.
ci:
    cargo fmt --check
    just clippy-fast
    just test-fast

# Coverage commands
coverage:
    cargo llvm-cov

coverage-report:
    cargo llvm-cov report --text

coverage-html:
    cargo llvm-cov --html --open
