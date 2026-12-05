# Operator binary name, kept in step with Cargo.toml.
BIN := postgres-operator
CRD_OUT := deploy/base/crd.yaml

.PHONY: help lint fmt test crd docker kind-e2e

help: ## list the targets
	@grep -hE '^[a-z0-9-]+:.*## ' $(MAKEFILE_LIST) | sed 's/:.*## /  -  /'

lint: ## fmt --check plus clippy with warnings as errors
	cargo fmt --all -- --check
	cargo clippy --all-targets -- -D warnings

fmt: ## rewrite sources with rustfmt
	cargo fmt --all

test: ## unit tests (no cluster needed)
	cargo test

crd: ## regenerate the CRD manifest from the Rust types
	cargo run --example crd-gen > $(CRD_OUT)

docker: ## build the operator image
	docker build -t $(BIN):dev .

kind-e2e: ## end-to-end test on a throwaway kind cluster
	./hack/test-kind.sh
