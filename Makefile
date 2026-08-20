build:
	@cargo build --workspace --all-features --locked

check:
	@cargo check --workspace --all-targets --all-features --locked

test:
	@cargo nextest run --all-features --locked

test-contract:
	@cargo test -p holtfs --test contract_matrix --all-features --locked -- --ignored --nocapture
	@cargo test -p holtfs-cli --test doctor_contract --all-features --locked -- --ignored --nocapture

fmt:
	@cargo +nightly fmt

fmt-check:
	@cargo +nightly fmt -- --check

clippy:
	@cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

clippy-strict:
	@cargo clippy --workspace --lib --bins --examples --all-features --locked -- -D warnings -W clippy::unwrap_used -W clippy::expect_used -W clippy::indexing_slicing -W clippy::panic
	@cargo clippy --workspace --tests --all-features --locked -- -D warnings

doc:
	@RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked

audit:
	@audit_db_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$audit_db_root"' EXIT; \
		cargo audit --db "$$audit_db_root/advisory-db"

deny:
	@cargo deny check

typos:
	@typos

run:
	@cargo run -p holtfs-cli --bin holtfs

changelog:
	@git cliff -o CHANGELOG.md

release:
	@cargo release tag --execute
	@git cliff -o CHANGELOG.md
	@git commit -a -n -m "chore: update CHANGELOG.md" || true
	@cargo release push --execute

.PHONY: build check test test-contract fmt fmt-check clippy clippy-strict doc audit deny typos run changelog release
