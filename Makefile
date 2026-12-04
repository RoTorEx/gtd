.PHONY: cargo-target-dir install install-local setup-config setup-path build test lint fmt check run version package-release release release-tag release-push

PROJECT_NAME := $(notdir $(CURDIR))
BIN_NAME := $(PROJECT_NAME)
X_CLI_HOME := $(or $(GTD_INSTALL_DIR),$(HOME)/.gtd)
X_CLI_BIN_DIR := $(X_CLI_HOME)/bin
GTD_CONFIG_DIR := $(if $(XDG_CONFIG_HOME),$(XDG_CONFIG_HOME)/gtd,$(X_CLI_HOME))
GTD_CONFIG_FILE := $(or $(GTD_CONFIG),$(GTD_CONFIG_DIR)/config.toml)
CONSTRUCTION_SIDE := $(HOME)/construction_side
CARGO_TARGET_DIR ?= $(CONSTRUCTION_SIDE)/$(PROJECT_NAME)/target
DIST_DIR ?= $(CONSTRUCTION_SIDE)/$(PROJECT_NAME)/dist
export CARGO_TARGET_DIR

cargo-target-dir:
	@mkdir -p "$(CARGO_TARGET_DIR)"

install: install-local

install-local: package-release
	GTD_CONFIG="$(GTD_CONFIG_FILE)" sh scripts/install.sh --archive "$(DIST_DIR)/gtd-macos-aarch64.tar.gz" --dir "$(X_CLI_HOME)" --no-path-update
	@$(MAKE) setup-path

package-release: build
	mkdir -p "$(DIST_DIR)"
	tar -czf "$(DIST_DIR)/gtd-macos-aarch64.tar.gz" -C "$(CARGO_TARGET_DIR)/release" gtd -C "$(CURDIR)" config.example.toml
	cd "$(DIST_DIR)" && shasum -a 256 gtd-macos-aarch64.tar.gz > gtd-macos-aarch64.tar.gz.sha256

setup-config:
	@mkdir -p "$$(dirname "$(GTD_CONFIG_FILE)")"
	@if [ ! -f "$(GTD_CONFIG_FILE)" ]; then \
		cp config.example.toml "$(GTD_CONFIG_FILE)"; \
		printf "Created %s with the classic theme\n" "$(GTD_CONFIG_FILE)"; \
	else \
		printf "Preserved existing %s\n" "$(GTD_CONFIG_FILE)"; \
	fi

setup-path:
	@profile=""; \
	if [ -f "$(HOME)/.zshrc" ]; then profile="$(HOME)/.zshrc"; \
	elif [ -f "$(HOME)/.bashrc" ]; then profile="$(HOME)/.bashrc"; \
	else \
		case "$$(basename "$$SHELL")" in \
			zsh) profile="$(HOME)/.zshrc" ;; \
			bash) profile="$(HOME)/.bashrc" ;; \
		esac; \
	fi; \
	if [ -z "$$profile" ]; then \
		echo "Could not detect shell profile. Add this manually:"; \
		echo '  export PATH="$(X_CLI_BIN_DIR):$$PATH"'; \
		exit 0; \
	fi; \
	while [ -L "$$profile" ]; do \
		target="$$(readlink "$$profile")"; \
		case "$$target" in /*) profile="$$target" ;; *) profile="$$(dirname "$$profile")/$$target" ;; esac; \
	done; \
	block_start="# x-cli-$(PROJECT_NAME)"; \
	block_end="# /x-cli-$(PROJECT_NAME)"; \
	if grep -qF "$$block_start" "$$profile" 2>/dev/null; then \
		awk -v start="$$block_start" -v end="$$block_end" '$$0 == start { skip = 1; next } $$0 == end { skip = 0; next } !skip' "$$profile" > "$$profile.gtd.tmp" && mv "$$profile.gtd.tmp" "$$profile"; \
	fi; \
	printf '\n%s\nexport PATH="$(X_CLI_BIN_DIR):$$PATH"\n%s\n' "$$block_start" "$$block_end" >> "$$profile"; \
	echo "Updated $(X_CLI_BIN_DIR) PATH block in $$profile"; \
	echo 'Reload your shell or run: export PATH="$(X_CLI_BIN_DIR):$$PATH"'

build: cargo-target-dir
	cargo build --release --locked

test: cargo-target-dir
	cargo test

lint: cargo-target-dir
	cargo clippy --all-targets --all-features -- -D warnings

fmt:
	cargo fmt --all

check: cargo-target-dir
	cargo fmt --all -- --check
	cargo clippy --all-targets --all-features -- -D warnings
	cargo test

run: cargo-target-dir
	cargo run

version: cargo-target-dir
	cargo run --locked -- --version

release:
	sh scripts/release.sh

release-tag:
	@set -eu; \
	branch="$$(git branch --show-current)"; \
	test "$$branch" = "main" || { echo "ERROR: release tag must be created from main, not $$branch" >&2; exit 1; }; \
	test -z "$$(git status --porcelain)" || { echo "ERROR: commit or remove local changes before tagging" >&2; exit 1; }; \
	version="$$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"; \
	test -n "$$version" || { echo "ERROR: could not read version from Cargo.toml" >&2; exit 1; }; \
	! git rev-parse --verify "refs/tags/v$$version" >/dev/null 2>&1 || { echo "ERROR: tag v$$version already exists" >&2; exit 1; }; \
	git tag -a "v$$version" -m "Release $$version"; \
	echo "Created annotated tag v$$version"

release-push:
	@set -eu; \
	branch="$$(git branch --show-current)"; \
	test "$$branch" = "main" || { echo "ERROR: releases must be pushed from main, not $$branch." >&2; exit 1; }; \
	version="$$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"; \
	tag="v$$version"; \
	git rev-parse -q --verify "refs/tags/$$tag" >/dev/null || { echo "ERROR: missing $$tag. Run make release." >&2; exit 1; }; \
	test -z "$$(git status --porcelain)" || { echo "ERROR: release push requires a clean worktree and index." >&2; exit 1; }; \
	test "$$(git cat-file -t "refs/tags/$$tag")" = tag || { echo "ERROR: $$tag must be annotated." >&2; exit 1; }; \
	test "$$(git rev-parse HEAD)" = "$$(git rev-parse "refs/tags/$$tag^{commit}")" || { echo "ERROR: $$tag must point to HEAD." >&2; exit 1; }; \
	git push --no-follow-tags origin refs/heads/main:refs/heads/main; \
	git push --no-follow-tags origin "refs/tags/$$tag:refs/tags/$$tag"
