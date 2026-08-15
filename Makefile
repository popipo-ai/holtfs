build:
	@cargo build

check:
	@cargo check --all-targets --all-features

test:
	@cargo nextest run --all-features

fmt:
	@cargo +nightly fmt

fmt-check:
	@cargo +nightly fmt -- --check

clippy:
	@cargo clippy --all-targets --all-features -- -D warnings

clippy-strict:
	@cargo clippy --all-targets --all-features -- -D warnings -W clippy::pedantic -W clippy::unwrap_used -W clippy::expect_used -W clippy::indexing_slicing -W clippy::panic

doc:
	@RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

audit:
	@cargo audit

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

.PHONY: build check test fmt fmt-check clippy clippy-strict doc audit deny typos run changelog release
