.PHONY: build
build:
	cargo build --workspace --all-targets

.PHONY: test
test:
	cargo test --workspace

.PHONY: lint
lint:
	cargo clippy --all-targets --all-features --workspace -- -D warnings
	cargo machete
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items

.PHONY: fmt
fmt:
	cargo +nightly fmt --all
	dprint fmt

.PHONY: install
install:
	cargo install --locked --path crates/synto
