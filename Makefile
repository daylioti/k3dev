.PHONY: setup check fmt clippy test helpers build release clean ci

# Setup development environment
setup:
	git config core.hooksPath .githooks
	@echo "Git hooks configured"

# Run the checks of CI's Linux job (CI builds with --release; this builds debug)
check: fmt clippy build test helpers

# Check formatting
fmt:
	cargo fmt --all -- --check

# Run clippy, with and without the desktop app
clippy:
	cargo clippy --all-targets --all-features -- -D warnings
	cargo clippy --all-targets --no-default-features -- -D warnings

# Run tests
test:
	cargo test --all-features

# Check the binaries that run inside the cluster container (Linux only). They
# are crates of their own, so the commands above skip them. Their own target
# directories may belong to root after a Docker build of the assets.
helpers:
	cargo fmt --manifest-path agent/Cargo.toml -- --check
	cargo fmt --manifest-path net/Cargo.toml -- --check
	for crate in agent criproxy net; do \
		cargo clippy --manifest-path $$crate/Cargo.toml --target-dir target/helpers --all-targets -- -D warnings || exit 1; \
		cargo test --manifest-path $$crate/Cargo.toml --target-dir target/helpers || exit 1; \
	done

# Build debug
build:
	cargo build

# Build release
release:
	cargo build --release

# Clean build artifacts
clean:
	cargo clean

# Run CI's Linux job locally with act (requires: sudo pacman -S act)
ci:
	act -j check-linux
