PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
CARGO_TARGET_DIR ?= target

.PHONY: install
install:
	cargo build --release --locked --bin grove --target-dir "$(CARGO_TARGET_DIR)"
	install -Dm755 "$(CARGO_TARGET_DIR)/release/grove" "$(DESTDIR)$(BINDIR)/grove"
