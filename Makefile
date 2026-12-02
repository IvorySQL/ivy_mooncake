PG_VERSION ?= pg18
# The PostgreSQL to build for. A PG_CONFIG from the command line or the environment wins; otherwise it is the one
# `cargo pgrx init` registered for PG_VERSION, looked up once here. Targets that need it check it (check-pg-config), so
# targets that don't, such as duckdb_mooncake, work without cargo-pgrx.
ifndef PG_CONFIG
PG_CONFIG := $(shell cargo pgrx info pg-config $(PG_VERSION) 2>/dev/null)
endif
# A relative path would break in pg_duckdb's make, which runs in another directory; a bare name is looked up on PATH.
ifneq (,$(findstring /,$(PG_CONFIG)))
override PG_CONFIG := $(abspath $(PG_CONFIG))
endif
export PG_CONFIG
# Select the pgrx pg feature from PG_VERSION instead of relying on the
# Cargo default. Keeps the build target and PG_CONFIG in sync.
PG_FEATURES := --no-default-features --features $(PG_VERSION),bgworker
MAKEFLAGS += --no-print-directory

# Offline builds: `make OFFLINE=1 install` (etc). cargo-pgrx spawns its own
# cargo and exposes no --offline/--config flag, so we gate two ways cargo always
# honors: the CARGO_NET_OFFLINE env var, and auto-discovery of .cargo/config.toml.
# $(CARGO) temporarily swaps the vendored-source config in as .cargo/config.toml
# for the duration of the build and always restores the online one afterward
# (trap covers a failed/interrupted cargo; only SIGKILL can leave the .bak).
# Requires a pre-populated vendor/ (see .cargo/config.offline.toml); we fail
# loudly if it's missing rather than silently falling back to the network.
ifdef OFFLINE
export CARGO_NET_OFFLINE := true
CARGO := test -d vendor || { echo "OFFLINE=1 but vendor/ is missing. Run 'cargo vendor --locked --manifest-path Cargo.toml --sync ivy_moonlink/Cargo.toml vendor/' on a connected machine (or unpack the offline bundle) first." >&2; exit 1; } && \
	cp .cargo/config.toml .cargo/config.toml.online.bak && \
	cp .cargo/config.offline.toml .cargo/config.toml && \
	trap 'mv -f .cargo/config.toml.online.bak .cargo/config.toml' EXIT INT TERM && \
	cargo
else
CARGO := cargo
endif

.PHONY: help duckdb-version check-pg-config check-rust-postgres clean ivy_duckdb_mooncake format install package ivy_duckdb run test test-ivorysql offline-bundle install-duckdb-extensions

help:
	@echo "Usage: make <COMMAND> [OPTIONS]"
	@echo ""
	@echo "Commands:"
	@echo "  run           Build and run pg_mooncake for development"
	@echo "  install       Build and install pg_mooncake"
	@echo "  ivy_duckdb    Build and install ivy_duckdb"
	@echo "  package       Build an installation package for release"
	@echo "  format        Format the codebase"
	@echo "  test          Run all tests"
	@echo "  test-ivorysql Oracle 类型 x pg_duckdb 回归（需已运行的 Oracle 模式 IvorySQL）"
	@echo "  offline-bundle  Produce a self-contained tarball for air-gapped build (run online)"
	@echo "  clean         Remove build artifacts"
	@echo ""
	@echo "Options:"
	@echo "  PG_VERSION    pg14, pg15, pg16, pg17, pg18 (default), or pg19"
	@echo "  OFFLINE=1     Build Rust crates from vendor/ with no network (see .cargo/config.offline.toml)"
	@echo "  PG_CONFIG     pg_config of the PostgreSQL to build for (default: the one cargo pgrx init"
	@echo "                registered for PG_VERSION); must be the same major as PG_VERSION"

check-pg-config:
	@if [ -z "$(PG_CONFIG)" ]; then \
		echo "PG_CONFIG is empty: run cargo pgrx init --$(PG_VERSION) <path to pg_config>, or pass PG_CONFIG=<path to pg_config>" >&2; \
		exit 1; \
	fi
	@includedir=$$("$(PG_CONFIG)" --includedir-server 2>/dev/null); \
	major=$$(sed -n 's/^#define PG_MAJORVERSION "\([0-9][0-9]*\)".*/\1/p' "$$includedir/pg_config.h" 2>/dev/null); \
	if [ -z "$$major" ]; then echo "PG_CONFIG=$(PG_CONFIG) is not a working pg_config" >&2; exit 1; fi; \
	if [ "pg$$major" != "$(PG_VERSION)" ]; then \
		echo "PG_CONFIG=$(PG_CONFIG) is PostgreSQL $$major, but PG_VERSION=$(PG_VERSION); pass PG_VERSION=pg$$major" >&2; \
		exit 1; \
	fi

# pg_mooncake must pin rust-postgres to the revision moonlink uses, or Cargo builds a second copy of it.
check-rust-postgres:
	@ours=$$(sed -n 's/.*rust-postgres\.git", rev = "\([0-9a-f]*\)".*/\1/p' Cargo.toml | sort -u); \
	theirs=$$(grep -i 'rust-postgres' ivy_moonlink/Cargo.toml | sed -n 's/.*rev = "\([0-9a-f]*\)".*/\1/p' | sort -u); \
	if [ -z "$$ours" ] || [ -z "$$theirs" ] || [ "$$(echo "$$ours" | wc -l)" != 1 ] || [ "$$ours" != "$$theirs" ]; then \
		echo "rust-postgres revisions differ: Cargo.toml has [$$ours], ivy_moonlink/Cargo.toml has [$$theirs]" >&2; \
		exit 1; \
	fi; \
	echo "rust-postgres pinned to $$ours, as in moonlink"

clean:
	@cargo clean

DUCKDB_VERSION := $(shell sed -n 's/^DUCKDB_VERSION = //p' ivy_duckdb/Makefile 2>/dev/null)

duckdb-version:
	@test -n "$(DUCKDB_VERSION)"
	@echo "$(DUCKDB_VERSION)"

ivy_duckdb_mooncake:
	@test -f ivy_duckdb/third_party/duckdb/CMakeLists.txt || { echo "Initialize ivy_duckdb and its DuckDB submodule first" >&2; exit 1; }
	@$(MAKE) -C ivy_duckdb_mooncake GEN=ninja \
		DUCKDB_SRCDIR=../ivy_duckdb/third_party/duckdb OVERRIDE_GIT_DESCRIBE=$(DUCKDB_VERSION) \
		EXT_FLAGS="-DDUCKDB_OPTIMIZATION_PROFILE=NONE $(EXT_FLAGS)"

format:
	@cargo fmt
	@cargo clippy

install: check-pg-config
	@$(CARGO) pgrx install --release --pg-config "$(PG_CONFIG)" $(PG_FEATURES)
ifdef OFFLINE
	@$(MAKE) install-duckdb-extensions
endif

# Air-gapped runtime files: place the bundled mooncake.duckdb_extension under
# the Postgres sharedir so it is tied to the installation, not to any one data
# directory (survives re-initdb, no PGDATA needed at install time). Requires
# one line in postgresql.conf pointing DuckDB's extension cache there:
#   duckdb.extension_directory = '<sharedir>/pg_duckdb/extensions'
# DuckDB appends <version>/<platform>/ itself, which is exactly the layout the
# offline bundle ships. With the file pre-placed, the runtime
# `INSTALL mooncake FROM community` is a zero-network cache hit.
install-duckdb-extensions:
	@test -d offline-deps/duckdb-extensions || { echo "offline-deps/duckdb-extensions missing. Run 'make offline-bundle' on a connected machine (or unpack the offline bundle) first." >&2; exit 1; }
	@dest="$$($(PG_CONFIG) --sharedir)/pg_duckdb/extensions"; \
	mkdir -p "$$dest"; \
	cp -r offline-deps/duckdb-extensions/. "$$dest/"; \
	echo "duckdb extensions installed to $$dest"; \
	echo "add to postgresql.conf:  duckdb.extension_directory = '$$dest'"

package: check-pg-config
	@$(CARGO) pgrx package --pg-config "$(PG_CONFIG)" $(PG_FEATURES)

ivy_duckdb: check-pg-config
	@$(MAKE) -C ivy_duckdb install -j$(shell nproc) PG_CONFIG="$(PG_CONFIG)"

run: ivy_duckdb
	@$(CARGO) pgrx run $(PG_VERSION) $(PG_FEATURES)

test: check-pg-config
	@rm -f tests/pg_regress/regression.diffs
	@$(CARGO) pgrx regress $(PG_VERSION) --resetdb $(PG_FEATURES)
	@if [ -e tests/pg_regress/regression.diffs ]; then \
		cat tests/pg_regress/regression.diffs; \
		exit 1; \
	fi

# Oracle 类型 x pg_duckdb 执行路径回归。跑在**已运行的** IvorySQL 实例上
# （Oracle 模式 initdb，shared_preload_libraries 含 liboracle_parser,ivorysql_ora,pg_duckdb）。
# pg_regress 的 --temp-instance 起出来的簇是 native PG 模式，用不了，所以要
# 用 PGHOST/PGPORT 指向真实实例：
#   PGHOST=127.0.0.1 PGPORT=1521 make test-ivorysql
test-ivorysql:
	@$(MAKE) -C ivy_duckdb check-regression-ivorysql

# Run on a CONNECTED machine. Gathers submodules + vendored crates + the httpfs
# extension source into dist/ivy_mooncake-offline-*.tar.gz for air-gapped build.
offline-bundle:
	@scripts/make-offline-bundle.sh
