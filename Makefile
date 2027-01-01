.PHONY: test verify lint install images chart check-package
HELM ?= helm
CRATES := agent-operator agent-operator/controller tools agent-tui codex-proxy e2e tests/architecture grove-init sdk/rust
REGISTRY ?= grove
VERSION ?= local
test:
	@set -e; for crate in $(CRATES); do cargo test --locked --manifest-path "$$crate/Cargo.toml"; done
	python3 -B -m unittest discover -s tests
verify:
	./agent-operator/verify.sh
	./codex-proxy/verify.sh
lint:
	$(HELM) lint chart -f chart/example.yaml
	@set -e; for crate in $(CRATES); do cargo clippy --locked --all-targets --manifest-path "$$crate/Cargo.toml" -- -D warnings; done
install:
	$(MAKE) -C agent-tui install
images:
	docker build -f agent-operator/Containerfile -t $(REGISTRY)/operator:$(VERSION) .
	docker build -f tools/Containerfile -t $(REGISTRY)/tools:$(VERSION) .
	docker build -f codex-proxy/Containerfile -t $(REGISTRY)/codex-proxy:$(VERSION) codex-proxy
chart:
	$(HELM) lint chart -f chart/example.yaml
	$(HELM) package chart -d target $(if $(CHART_VERSION),--version $(CHART_VERSION))

check-package:
	HELM="$(HELM)" python3 -B tests/check_package.py
