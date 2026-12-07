# The checks CI runs, by the same names. `just check` runs them all.

set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]

# List the recipes.
default:
    @just --list

# Everything CI checks.
check: fmt-check clippy test deny machete

# Format the code.
fmt:
    cargo fmt --all

# Fail if the code is not formatted.
fmt-check:
    cargo fmt --all --check

# The lint floor in Cargo.toml and clippy.toml, warnings as errors.
clippy:
    cargo clippy --workspace --all-targets --locked -- -D warnings

# Run the tests.
test:
    cargo test --workspace --locked

# Vulnerabilities, licences and sources of every dependency (deny.toml).
deny:
    cargo deny --workspace check

# Dependencies Cargo.toml names but the code never uses.
machete:
    cargo machete
