PG_VERSION ?= pg18
export PG_CONFIG := $(shell cargo pgrx info pg-config $(PG_VERSION))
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

.PHONY: help clean ivy_duckdb_mooncake format install package ivy_duckdb run test test-ivorysql offline-bundle install-duckdb-extensions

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
	@echo "  PG_VERSION    pg14, pg15, pg16, pg17, or pg18 (default); selects pgrx feature + pg_config"
	@echo "  OFFLINE=1     Build Rust crates from vendor/ with no network (see .cargo/config.offline.toml)"

clean:
	@cargo clean

DUCKDB_VERSION := $(shell sed -n 's/^DUCKDB_VERSION = //p' ivy_duckdb/Makefile 2>/dev/null)

ivy_duckdb_mooncake:
	@$(MAKE) -C ivy_duckdb_mooncake GEN=ninja OVERRIDE_GIT_DESCRIBE=$(DUCKDB_VERSION)

format:
	@cargo fmt
	@cargo clippy

install:
	@$(CARGO) pgrx install --release -c $(PG_CONFIG) $(PG_FEATURES)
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

package:
	@$(CARGO) pgrx package -c $(PG_CONFIG) $(PG_FEATURES)

ivy_duckdb:
	@$(MAKE) -C ivy_duckdb install -j$(shell nproc)

run: ivy_duckdb
	@$(CARGO) pgrx run $(PG_VERSION) $(PG_FEATURES)

test:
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
