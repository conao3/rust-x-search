.PHONY: check verify
check: verify
	cargo build --locked --release

verify:
	cargo fmt --all -- --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked
