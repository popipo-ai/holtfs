# HoltFS pure-SQL PostgreSQL extension (Pigsty `pgext` form).
#
# `generate` re-emits holtfs.control + holtfs--<VERSION>.sql from the deterministic
# Rust compiler; `make install` then installs them through PGXS.
#
#   make generate VERSION=0.2.0
#   make install PG_CONFIG=/usr/lib/postgresql/17/bin/pg_config
#
# The files are generated, not hand-edited: the single source of truth is
# `crates/schema/src/kernel` plus `crates/schema/migrations/postgres`.

EXTENSION = holtfs
VERSION ?= 0.2.0
DATA = holtfs--$(VERSION).sql

PG_CONFIG ?= pg_config
PGXS := $(shell $(PG_CONFIG) --pgxs)
include $(PGXS)

.PHONY: generate
generate:
	holtfs --database-url postgres://postgres@localhost/placeholder kernel package --version $(VERSION) --out ../../target/kernel-packages
	cp ../../target/kernel-packages/pgext/holtfs.control .
	cp ../../target/kernel-packages/pgext/holtfs--$(VERSION).sql .
	cp ../../target/kernel-packages/pgext/post_install_grants.sql .
