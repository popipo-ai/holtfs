UNIFFI_GO_TAG := v0.7.1+v0.31.0
UNIFFI_GO_REV := 0b7fb4ceef12021bd7f790cc516fa9133e001813
CARGO_ZIGBUILD_VERSION := 0.23.0
ZIG_VERSION := 0.16.0
SDK_GO_TOOL_ROOT := $(CURDIR)/target/sdk-tools/uniffi-bindgen-go/$(UNIFFI_GO_REV)
SDK_GO_BINDGEN := $(SDK_GO_TOOL_ROOT)/bin/uniffi-bindgen-go
# 与锁定 revision 对应的预编译生成器（仓库 tools release 资产，SHA256 固定）。
SDK_GO_BINDGEN_RELEASE := tools-uniffi-bindgen-go-0b7fb4c
SDK_GO_BINDGEN_SHA256 := ad8fea85e22b40f830fde6cb29c502ff76092d6e6af5181b69bc719a8339e8bb
SDK_CARGO_ZIGBUILD_ROOT := $(CURDIR)/target/sdk-tools/cargo-zigbuild/$(CARGO_ZIGBUILD_VERSION)
SDK_CARGO_ZIGBUILD := $(SDK_CARGO_ZIGBUILD_ROOT)/bin/cargo-zigbuild
# ?=：跨容器生成时随 CARGO_TARGET_DIR 覆盖（否则拷进的是宿主机平台的归档）。
SDK_GO_LIBRARY ?= $(CURDIR)/target/debug/libholtfs_sdk_ffi.a
SDK_GO_RELEASE_LIBRARY := $(CURDIR)/target/release/libholtfs_sdk_ffi.a
SDK_GO_NATIVE_GLIBC := $(CURDIR)/sdk-golang/internal/native/linux_amd64_glibc/libholtfs_sdk_ffi.a
SDK_GO_BINDING_OUT ?= sdk-golang/internal
# sdk-ffi 的 cdylib 路径（bindgen 的输入）；跨容器生成时按 CARGO_TARGET_DIR 覆盖。
SDK_GO_FFI_SHARED ?= target/debug/libholtfs_sdk_ffi.so
SDK_PACKAGE_OUT := $(CURDIR)/target/sdk-packages
SDK_CLI_RELEASE := $(CURDIR)/target/release/holtfs
SDK_VERSION := 0.2.0
SDK_HOST_RUSTFLAGS := --remap-path-prefix=$(CURDIR)=. --remap-path-prefix=$(HOME)=.
SDK_CONTAINER_RUSTFLAGS := --remap-path-prefix=/io=. --remap-path-prefix=/root=.
# C/C++ 编译不吃 RUSTFLAGS；静态归档（.a）未被 strip，build script 编出的 C
# 对象会把源码绝对路径带进符号表，sdk-artifact-audit 的泄漏扫描依赖此映射。
SDK_HOST_CFLAGS := -ffile-prefix-map=$(CURDIR)=. -ffile-prefix-map=$(HOME)=.
MATURIN_IMAGE := ghcr.io/pyo3/maturin:v1.14.1@sha256:2665227312dd1eab1c29c70a001dc8aac53155a2d048bede3b2df7f1691c8e38
MATURIN_MUSL_IMAGE := holtfs-maturin-musllinux:1.14.1-clang
PYTHON_MUSL_SMOKE_IMAGE := python:3.14-alpine@sha256:05b2b8b732ecd268fee8727a369f936f022d1321b59befd13c30ede22769dcdc

build:
	@cargo build --workspace --all-features --locked

check:
	@cargo check --workspace --all-targets --all-features --locked

test:
	@cargo nextest run --all-features --locked

test-contract:
	@cargo test -p holtfs --test contract_matrix --all-features --locked -- --ignored --nocapture
	@cargo test -p holtfs --test pg_kernel_mixed --all-features --locked -- --ignored --nocapture
	@cargo test -p holtfs --test pg_kernel_versions --all-features --locked -- --ignored --nocapture
	@cargo test -p holtfs --test layout_gates --all-features --locked -- --ignored --nocapture
	@cargo test -p holtfs-cli --test doctor_contract --all-features --locked -- --ignored --nocapture
	@cargo test -p holtfs-cli --test adopt_contract --all-features --locked -- --ignored --nocapture
	@cargo test -p holtfs-cli --test mcp_contract --all-features --locked -- --ignored --nocapture

# 0025 Phase 5：pg_tle（Supabase）与 Pigsty pgext 纯 SQL 扩展包。纯离线、逐字节确定。
kernel-package:
	@cargo run -q -p holtfs-cli -- --database-url postgres://postgres@localhost/placeholder kernel package --out target/kernel-packages

# 0025 Phase 5 容器实测：非 superuser 安装 + runtime 全链路 + doctor 零 FAIL。
# 需要 Docker（本地 Colima：DOCKER_HOST=unix://$HOME/.colima/default/docker.sock）。
test-kernel-packaging:
	@cargo test -p holtfs-cli --test pg_kernel_packaging --all-features --locked -- --ignored --nocapture

# legacy-adoption 示例的端到端回归（0018 Phase 7 + 0021 §2.1 全流程；逐项断言）。
# 场景一（full 档三表闭包）与场景二（current_only 单表）共用一条 §2.1 流水线：
# 裸 baseline → scan → doctor 投票 → managed provision（不 claim）→ conformance +
# 两侧授权（含 control 只读收紧）→ verify（PENDING）→ bound claim → doctor → 代表读写。
# R7：起步无 managed schema/授权；provision 后 control 存在但无 fingerprint 行。
# R8：已合规单表零 DDL（catalog 先 PASS）；缺列/约束先 FAIL、合约化后通过；
#     宿主拒绝变更（frozen）持续 FAIL = 不可接管。
# 断言纪律：每个 grep 用 && 串联——任一断言失败即终止（;; 串联会让中间断言失效）。
example-legacy-adoption:
	-docker rm -f holtfs-legacy-example 2>/dev/null
	docker run --rm -d --name holtfs-legacy-example \
		-e POSTGRES_PASSWORD=postgres -p 55432:5432 postgres:17.6-alpine >/dev/null
	@for i in $$(seq 1 30); do \
		docker exec holtfs-legacy-example pg_isready -U postgres >/dev/null 2>&1 && exit 0; \
		sleep 1; \
	done; \
	echo "PostgreSQL did not become ready" >&2; exit 1
	docker exec -i holtfs-legacy-example psql -U postgres -v ON_ERROR_STOP=1 \
		< examples/legacy-adoption/sql/legacy_baseline.sql >/dev/null
	docker exec -i holtfs-legacy-example psql -U postgres -v ON_ERROR_STOP=1 \
		< examples/legacy-adoption/sql/current_only_baseline.sql >/dev/null
	@test=$$(docker exec holtfs-legacy-example psql -U postgres -tAc \
		"SELECT count(*) FROM pg_namespace WHERE nspname IN ('holtfs','holtfs_co')"); \
	[ "$$test" = "0" ] || { echo "R7: baseline must start without any managed schema" >&2; exit 1; }
	@out=$$(cargo run -q -p holtfs-cli -- --json adopt scan \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--host-schema legacy --host-schema legacy_co 2>&1) && \
	echo "$$out" | python3 -m json.tool | head -40 && \
	echo "$$out" | grep -q '"command":"adopt_scan"' && \
	echo "$$out" | grep -q '"scan_contract_version":1' && \
	echo "$$out" | grep -q '"name":"legacy.files"' && \
	echo "$$out" | grep -q '"has_parent_link":"present"' && \
	echo "$$out" | grep -q '"name":"legacy_co.documents_compliant"' && \
	echo "$$out" | grep -q '"result":"conforms","rule":"content_shape"' && \
	echo "$$out" | grep -q '"sibling_unique_like":"present"'
	@out=$$(cargo run -q -p holtfs-cli -- doctor --config examples/legacy-adoption/holtfs.yaml 2>&1 || true) && \
	echo "$$out" && \
	echo "$$out" | grep -q "FAIL] layout_catalog" && \
	echo "$$out" | grep -q "FAIL] layout_fingerprint"
	cargo run -q -p holtfs-cli -- migrate up --config examples/legacy-adoption/holtfs.provision.yaml
	cargo run -q -p holtfs-cli -- migrate up --config examples/legacy-adoption/holtfs.co-provision.yaml
	@test=$$(docker exec holtfs-legacy-example psql -U postgres -tAc \
		"SELECT (SELECT count(*) FROM holtfs.control WHERE key = 'layout_fingerprint') + (SELECT count(*) FROM holtfs_co.control WHERE key = 'layout_fingerprint')"); \
	[ "$$test" = "0" ] || { echo "R7: managed provision must not claim a fingerprint" >&2; exit 1; }
	@out=$$(cargo run -q -p holtfs-cli -- adopt verify \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--layout examples/legacy-adoption/layouts/co-compliant.bound.yaml \
		--runtime-role holtfs_runtime_co --managed-schema holtfs_co 2>&1 || true) && \
	echo "$$out" && \
	echo "$$out" | grep -q "PASS] catalog" && \
	echo "$$out" | grep -q "FAIL] privileges"
	@out=$$(cargo run -q -p holtfs-cli -- adopt verify \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--layout examples/legacy-adoption/layouts/co-deficient.bound.yaml \
		--runtime-role holtfs_runtime_co --managed-schema holtfs_co 2>&1 || true) && \
	echo "$$out" && \
	echo "$$out" | grep -q "FAIL] catalog"
	docker exec -i holtfs-legacy-example psql -U postgres -v ON_ERROR_STOP=1 \
		< examples/legacy-adoption/sql/additive_conformance.sql >/dev/null
	docker exec -i holtfs-legacy-example psql -U postgres -v ON_ERROR_STOP=1 \
		< examples/legacy-adoption/sql/current_only_conformance.sql >/dev/null
	@out=$$(cargo run -q -p holtfs-cli -- adopt verify \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--layout examples/legacy-adoption/layouts/full.bound.yaml \
		--runtime-role holtfs_runtime --managed-schema holtfs 2>&1) && \
	echo "$$out" && \
	echo "$$out" | grep -q "PENDING] fingerprint" && \
	echo "$$out" | grep -q "PASS] catalog" && \
	echo "$$out" | grep -q "PASS] privileges" && \
	echo "$$out" | grep -q "PASS] managed_privileges" && \
	echo "$$out" | grep -q "GRANT draft"
	@out=$$(cargo run -q -p holtfs-cli -- adopt verify \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--layout examples/legacy-adoption/layouts/co-compliant.bound.yaml \
		--runtime-role holtfs_runtime_co --managed-schema holtfs_co 2>&1) && \
	echo "$$out" && \
	echo "$$out" | grep -q "PENDING] fingerprint"
	@out=$$(cargo run -q -p holtfs-cli -- adopt verify \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--layout examples/legacy-adoption/layouts/co-deficient.bound.yaml \
		--runtime-role holtfs_runtime_co --managed-schema holtfs_co 2>&1) && \
	echo "$$out" && \
	echo "$$out" | grep -q "PENDING] fingerprint" && \
	echo "$$out" | grep -q "PASS] catalog"
	cargo run -q -p holtfs-cli -- migrate up --config examples/legacy-adoption/holtfs.migrate.yaml | grep "fingerprint claimed"
	cargo run -q -p holtfs-cli -- migrate up --config examples/legacy-adoption/holtfs.co-migrate.yaml | grep "fingerprint claimed"
	@out=$$(cargo run -q -p holtfs-cli -- adopt verify \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--layout examples/legacy-adoption/layouts/full.bound.yaml \
		--runtime-role holtfs_runtime --managed-schema holtfs 2>&1) && \
	echo "$$out" | grep -q "PASS] fingerprint"
	@out=$$(cargo run -q -p holtfs-cli -- adopt verify \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--layout examples/legacy-adoption/layouts/co-compliant.bound.yaml \
		--runtime-role holtfs_runtime_co --managed-schema holtfs_co 2>&1) && \
	echo "$$out" | grep -q "PASS] fingerprint"
	@out=$$(cargo run -q -p holtfs-cli -- adopt verify \
		--operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
		--layout examples/legacy-adoption/layouts/co-frozen.bound.yaml \
		--runtime-role holtfs_runtime_co --managed-schema holtfs_co 2>&1 || true) && \
	echo "$$out" && \
	echo "$$out" | grep -q "FAIL] catalog"
	@out=$$(cargo run -q -p holtfs-cli -- doctor --config examples/legacy-adoption/holtfs.yaml 2>&1) && \
	echo "$$out" && \
	echo "$$out" | grep -q "PASS] layout_catalog" && \
	echo "$$out" | grep -q "PASS] layout_constraints" && \
	echo "$$out" | grep -q "PASS] layout_privileges" && \
	echo "$$out" | grep -q "PASS] layout_data_invariants" && \
	echo "$$out" | grep -q "PASS] layout_write_probes" && \
	echo "$$out" | grep -q "PASS] pg_kernel"
	@out=$$(cargo run -q -p holtfs-cli -- doctor --config examples/legacy-adoption/holtfs.co.yaml 2>&1) && \
	echo "$$out" && \
	echo "$$out" | grep -q "PASS] layout_catalog" && \
	echo "$$out" | grep -q "PASS] layout_constraints" && \
	echo "$$out" | grep -q "PASS] layout_privileges" && \
	echo "$$out" | grep -q "PASS] layout_data_invariants" && \
	echo "$$out" | grep -q "PASS] layout_write_probes" && \
	echo "$$out" | grep -q "PASS] pg_kernel"
	@out=$$(cargo run -q -p holtfs-cli -- sh --config examples/legacy-adoption/holtfs.yaml \
		--workspace aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa \
		-c "ls -- / && mkdir -p -- /docs && echo adopted > /docs/a.md && mv -- /docs/a.md /docs/b.md && cat -- /docs/b.md && log --last 3" 2>&1) && \
	echo "$$out" && \
	echo "$$out" | grep -q "cover.png" && \
	echo "$$out" | grep -q "adopted"
	@out=$$(cargo run -q -p holtfs-cli -- sh --config examples/legacy-adoption/holtfs.co.yaml \
		--workspace bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb \
		-c "ls -- / && cat -- /handbook/readme.md && mkdir -p -- /drafts && echo co-adopted > /drafts/note.md && mv -- /drafts/note.md /drafts/note-2.md && cat -- /drafts/note-2.md && log --last 3" 2>&1) && \
	echo "$$out" && \
	echo "$$out" | grep -q "handbook" && \
	echo "$$out" | grep -q "Handbook" && \
	echo "$$out" | grep -q "co-adopted"
	docker rm -f holtfs-legacy-example >/dev/null
	@echo "example-legacy-adoption: OK"

fmt:
	@cargo +nightly fmt

fmt-check:
	@cargo +nightly fmt -- --check

clippy:
	@cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

clippy-strict:
	@cargo clippy --workspace --lib --bins --examples --all-features --locked -- -D warnings -W clippy::unwrap_used -W clippy::expect_used -W clippy::indexing_slicing -W clippy::panic
	@cargo clippy --workspace --tests --all-features --locked -- -D warnings

doc:
	@RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked

audit:
	@audit_db_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$audit_db_root"' EXIT; \
		cargo audit --db "$$audit_db_root/advisory-db"

deny:
	@cargo deny check

# 允许「裸错误插值进 FsError 消息」的文件清单（每个都有明确理由，新增豁免需同步注释）：
# - db/src/error.rs、storage/src/s3.rs、schema/src/lib.rs：错误归类映射器本体
# - db/src/{sqlite,postgres}/row.rs：仅插值 uuid/chrono/serde 转换错误（类型描述串，无秘密）
# - db/src/{sqlite,postgres}/adapter.rs、db/src/shared/fingerprint.rs：仅插值 serde_json/TryFrom 转换错误
# - storage/src/local_fs.rs：仅插值 tokio::fs 的 std::io::Error（纯 OS 错误串，tokio 不附带路径）
# - storage/src/oss.rs：OpenDAL 错误归类映射器本体（opendal::Error 的 Display 可能携带
#   endpoint/bucket/签名 query，只允许在本文件内转述为固定分类短语）
# - cli/src/doctor.rs：只命名 sqlx::Error 用于构造 Decode 包装，从不插值驱动原文
# - core/src/types/objects.rs：仅插值 serde_json 转换错误（upload result 解码；同 row.rs 先例）
REDACTION_LINT_ALLOW := \
	crates/db/src/error.rs \
	crates/storage/src/s3.rs \
	crates/storage/src/oss.rs \
	crates/schema/src/lib.rs \
	crates/db/src/sqlite/row.rs \
	crates/db/src/postgres/row.rs \
	crates/db/src/sqlite/adapter.rs \
	crates/db/src/postgres/adapter.rs \
	crates/db/src/shared/fingerprint.rs \
	crates/storage/src/local_fs.rs \
	crates/core/src/types/objects.rs

error-redaction-lint:
	@# 驱动原始错误类型不得出现在归类映射器之外（防止新代码路径直接持有/转述驱动报错）
	@bad=$$(grep -rlnE 'sqlx::Error|object_store::Error|reqwest::Error|opendal::Error' \
		crates/*/src --include='*.rs' \
		| grep -vF -e crates/db/src/error.rs -e crates/storage/src/s3.rs \
			-e crates/storage/src/oss.rs -e crates/schema/src/lib.rs -e crates/cli/src/doctor.rs || true); \
	if [ -n "$$bad" ]; then \
		echo 'raw driver error types outside mapper modules:' >&2; echo "$$bad" >&2; exit 1; \
	fi
	@# 裸错误插值（{e}/{error}/{err}/{source}/{msg}）进 FsError 只允许在豁免文件内
	@# tr 先把文件折成单行：rustfmt 常把 format!( 与格式串拆到两行，逐行正则会漏掉它们
	@bad=""; \
	for f in $$(grep -rl 'FsError::new(' crates/*/src --include='*.rs'); do \
		if tr '\n' ' ' < "$$f" | grep -qE 'format!\( *"[^"]*\{(e|error|err|source|msg)\}'; then \
			skip=0; \
			for allowed in $(REDACTION_LINT_ALLOW); do \
				if [ "$$f" = "$$allowed" ]; then skip=1; fi; \
			done; \
			if [ "$$skip" = 0 ]; then bad="$$bad $$f"; fi; \
		fi; \
	done; \
	if [ -n "$$bad" ]; then \
		echo 'raw error interpolation into FsError outside the allowlist:' >&2; \
		echo "$$bad" >&2; exit 1; \
	fi

run:
	@cargo run -p holtfs-cli --bin holtfs

changelog:
	@git cliff -o CHANGELOG.md

prepare-release:
	@git cliff --unreleased --tag "v$(SDK_VERSION)" -o CHANGELOG.md
	@grep -qE '^## \[$(SDK_VERSION)\]' CHANGELOG.md

release: prepare-release
	@git add CHANGELOG.md
	@git diff --cached --quiet || git commit -n -m "chore: update CHANGELOG.md for v$(SDK_VERSION)"
	@cargo release tag --execute
	@cargo release push --execute

$(SDK_GO_BINDGEN):
	@mkdir -p "$(dir $(SDK_GO_BINDGEN))"
	@# 优先下载与锁定 revision 对应的预编译生成器（私有仓库资产，经 gh 认证；
	@# SHA256 固定）：CI runner（2C/8G）多次在源码编译期被 SIGTERM，本地复现
	@# 同约束容器 3.5 分钟即可完成，确认为 runner 基础设施问题。生成物完整性
	@# 的真正锚点是 sdk-go-check-generated 的零 diff 再生成门禁；需要审计式
	@# 重建时设 SDK_GO_BINDGEN_FROM_SOURCE=1 强制源码安装。
	@if [ -z "$(SDK_GO_BINDGEN_FROM_SOURCE)" ] && command -v gh >/dev/null && \
		gh release download "$(SDK_GO_BINDGEN_RELEASE)" --repo popipo-ai/holtfs \
			--pattern uniffi-bindgen-go-linux-amd64 \
			--dir "$(dir $(SDK_GO_BINDGEN))" --clobber 2>/dev/null; then \
		mv "$(dir $(SDK_GO_BINDGEN))/uniffi-bindgen-go-linux-amd64" "$(SDK_GO_BINDGEN)"; \
		actual="$$({ sha256sum "$(SDK_GO_BINDGEN)" 2>/dev/null \
			|| shasum -a 256 "$(SDK_GO_BINDGEN)"; } | awk '{print $$1}')"; \
		if [ "$$actual" != "$(SDK_GO_BINDGEN_SHA256)" ]; then \
			echo "uniffi-bindgen-go checksum mismatch: $$actual" >&2; \
			rm -f "$(SDK_GO_BINDGEN)"; exit 1; \
		fi; \
		chmod +x "$(SDK_GO_BINDGEN)"; \
	else \
		CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_BUILD_JOBS=2 \
			CARGO_PROFILE_DEBUG_DEBUG=0 CARGO_PROFILE_DEBUG_STRIP=debuginfo \
			cargo install --locked --debug --root "$(SDK_GO_TOOL_ROOT)" \
			--git https://github.com/NordSecurity/uniffi-bindgen-go.git \
			--rev "$(UNIFFI_GO_REV)" uniffi-bindgen-go; \
	fi

sdk-go-generate: $(SDK_GO_BINDGEN)
	@cargo build -p holtfs-sdk-ffi --locked
	@mkdir -p "$(SDK_GO_BINDING_OUT)"
	@"$(SDK_GO_BINDGEN)" "$(SDK_GO_FFI_SHARED)" \
		--crate holtfs_sdk_ffi \
		--config crates/sdk-ffi/uniffi.toml \
		--out-dir "$(SDK_GO_BINDING_OUT)"
	@sed -i '1i// Code generated by uniffi-bindgen-go $(UNIFFI_GO_TAG) ($(UNIFFI_GO_REV)). DO NOT EDIT.\n' \
		"$(SDK_GO_BINDING_OUT)/bindings/holtfs_sdk_ffi.go"
	@sed -i \
		-e 's#// TO[D]O: Remove this#// Preserve leftover bytes in ABI mismatch diagnostics.#' \
		-e 's#// TO[D]O: this is bad - all synchronization from ObjectRuntime.go is discarded here,#// Generator limitation: lowering an object value does not retain its temporary synchronization#' \
		-e 's#// because the handle will be decremented immediately after this function returns,#// guard. The public SDK never passes bridge objects back across FFI, so this path is unreachable.#' \
		-e '/and someone will be left holding onto a non-locked handle/d' \
		"$(SDK_GO_BINDING_OUT)/bindings/holtfs_sdk_ffi.go"
	@sed -i \
		-e 's#// This file was autogenerated by some hot garbage in the `uniffi` crate.#// Code generated by uniffi-bindgen-go $(UNIFFI_GO_TAG) ($(UNIFFI_GO_REV)). DO NOT EDIT.#' \
		-e 's#// Trust me, you don.t want to mess with it!#// Source interface: holtfs-sdk-ffi $(SDK_VERSION).#' \
		"$(SDK_GO_BINDING_OUT)/bindings/holtfs_ffi.h"
	@gofmt -w "$(SDK_GO_BINDING_OUT)/bindings/holtfs_sdk_ffi.go"

sdk-generate: sdk-go-generate

sdk-go-check-generated:
	@binding_check_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$binding_check_root"' EXIT; \
		$(MAKE) --no-print-directory sdk-go-generate SDK_GO_BINDING_OUT="$$binding_check_root"; \
		diff -u sdk-golang/internal/bindings/holtfs_sdk_ffi.go \
			"$$binding_check_root/bindings/holtfs_sdk_ffi.go"; \
		diff -u sdk-golang/internal/bindings/holtfs_ffi.h \
			"$$binding_check_root/bindings/holtfs_ffi.h"

sdk-check-generated: sdk-go-check-generated

sdk-go-native-dev:
	@cargo build -p holtfs-sdk-ffi --locked
	@mkdir -p "$(@D)" "$(dir $(SDK_GO_NATIVE_GLIBC))"
	@# virtiofs 挂载 + 大归档（600MB+）下裸 cp 实测会截断（链接报 archive has no
	@# index）——dd 写并 cmp 校验，宁可慢不可坏。
	@rm -f "$(SDK_GO_NATIVE_GLIBC)"
	@dd if="$(SDK_GO_LIBRARY)" of="$(SDK_GO_NATIVE_GLIBC)" bs=4M status=none
	@cmp "$(SDK_GO_LIBRARY)" "$(SDK_GO_NATIVE_GLIBC)"

test-sdk-go: sdk-go-generate sdk-go-native-dev
	@cd sdk-golang && go vet ./...
	@cd sdk-golang && go test -race ./...

test-sdk-go-musl:
	@docker build --file sdk-golang/Dockerfile.musl-test --target smoke \
		--tag holtfs-sdk-go-musl-test:local .
	@docker run --rm holtfs-sdk-go-musl-test:local

# Node SDK 的容器化门禁（darwin 开发机无法加载 linux/x64 的 .node——与
# sdk-golang/Dockerfile.glibc-test 同款先例；CI 的 ubuntu runner 原生跑
# test-sdk-node，二者等价）。
test-sdk-node-docker:
	@docker build --file sdk-node/Dockerfile.glibc-test \
		--tag holtfs-sdk-node-glibc-test:local .

test-sdk-go-contract:
	@contract_file="$(CURDIR)/sdk-golang/compose.contract.yaml"; \
		cleanup() { docker compose --file "$$contract_file" down --volumes --remove-orphans; }; \
		trap cleanup EXIT; \
		docker compose --file "$$contract_file" build test && \
		docker compose --file "$$contract_file" up --detach --wait postgres minio && \
		docker compose --file "$$contract_file" run --rm create-bucket && \
		docker compose --file "$$contract_file" run --rm bound-fixture && \
		docker compose --file "$$contract_file" run --rm current-only-fixture && \
		docker compose --file "$$contract_file" run --rm --no-deps test

# current_only 跨语言验收的 Node lane（0022 Phase 7）：复用 Go 契约栈
#（postgres + minio + current-only-fixture）+ 已建好的 glibc 门禁镜像跑
# sdk-node/test/current-only.test.js。本目标自带栈生命周期，与 test-sdk-go-contract
# 串行使用（共享 compose project，不可并发）。CI 的 ubuntu runner 原生路径见 ci.yml
# 注释说明；此入口同时是 darwin 开发机的可复现路径。
test-sdk-node-contract:
	@test -n "$$(docker images -q holtfs-sdk-node-glibc-test:local)" || { \
		echo "holtfs-sdk-node-glibc-test:local missing; run make test-sdk-node-docker first" >&2; \
		exit 1; }
	@contract_file="$(CURDIR)/sdk-golang/compose.contract.yaml"; \
		cleanup() { docker compose --file "$$contract_file" down --volumes --remove-orphans; }; \
		trap cleanup EXIT; \
		docker compose --file "$$contract_file" up --detach --wait postgres minio && \
		docker compose --file "$$contract_file" run --rm create-bucket && \
		docker compose --file "$$contract_file" run --rm current-only-fixture && \
		docker run --rm --network holtfs-sdk-go-contract_default \
			-e HOLTFS_TEST_DATABASE_URL=postgres://postgres:postgres@postgres:5432/postgres \
			-e HOLTFS_TEST_S3_ENDPOINT=http://minio:9000 \
			-e HOLTFS_TEST_S3_REGION=us-east-1 \
			-e HOLTFS_TEST_S3_BUCKET=holtfs-sdk-go-contract \
			-e HOLTFS_TEST_S3_ACCESS_KEY_ID=minioadmin \
			-e HOLTFS_TEST_S3_SECRET_ACCESS_KEY=minioadmin \
			-e NO_PROXY=minio,postgres,127.0.0.1,localhost \
			holtfs-sdk-node-glibc-test:local \
			sh -c 'cd sdk-node && node --test test/current-only.test.js'

sdk-node-install:
	@cd sdk-node && npm ci

$(SDK_CARGO_ZIGBUILD):
	@cargo install --locked --root "$(SDK_CARGO_ZIGBUILD_ROOT)" \
		--version "=$(CARGO_ZIGBUILD_VERSION)" cargo-zigbuild

sdk-node-build: sdk-node-install $(SDK_CARGO_ZIGBUILD)
	@test "$$(zig version)" = "$(ZIG_VERSION)"
	@cd sdk-node && PATH='$(SDK_CARGO_ZIGBUILD_ROOT)/bin:'"$$PATH" \
		RUSTFLAGS='$(SDK_HOST_RUSTFLAGS)' npm run build:native
	@cd sdk-node && npm run build:ts

test-sdk-node: sdk-node-build
	@cd sdk-node && npm run typecheck
	@cd sdk-node && npm test

# 0025 Phase 6：零 FFI TypeScript 薄客户端（`@holtfs/pg`）。纯 TypeScript，
# 无原生编译；`npm pack` 后在全新临时目录安装并导入核心 API，验证零编译安装面。
sdk-pg-install:
	@cd sdk-pg && npm ci

test-sdk-pg: sdk-pg-install
	@cd sdk-pg && npm run typecheck
	@cd sdk-pg && npm run build
	@cd sdk-pg && npm test
	@$(MAKE) --no-print-directory sdk-pg-pack-smoke

sdk-pg-pack-smoke:
	@set -euo pipefail; \
		tmp="$$(mktemp -d)"; \
		tgz="$$(cd sdk-pg && npm pack --silent | tail -n1)"; \
		tgz_path="$(CURDIR)/sdk-pg/$$tgz"; \
		cleanup() { rm -rf "$$tmp" "$$tgz_path"; }; \
		trap cleanup EXIT; \
		tar -tzf "$$tgz_path" | grep -qx 'package/LICENSE-MIT'; \
		tar -tzf "$$tgz_path" | grep -qx 'package/LICENSE-APACHE'; \
		cd "$$tmp"; \
		npm init -y >/dev/null; \
		npm install --no-audit --no-fund "$$tgz_path" >/dev/null; \
		node --input-type=module -e "\
			import { HoltFsBash, MemoryStorage, PG_SQLSTATE_TO_CODE, createHoltfsBashTool, validateWorkspacePath } from '@holtfs/pg'; \
			if (Object.keys(PG_SQLSTATE_TO_CODE).length !== 20) throw new Error('SQLSTATE map'); \
			if (validateWorkspacePath('/notes/a.md') !== '/notes/a.md') throw new Error('path'); \
			const storage = new MemoryStorage({ presign: true }); \
			if (!storage.capabilities().presign_put) throw new Error('presign'); \
			const bash = new HoltFsBash({ client: { read: async () => ({}) }, writeMode: 'readonly' }); \
			const tool = createHoltfsBashTool(bash); \
			if (!tool.inputSchema || !tool.execute) throw new Error('tool'); \
			console.log('@holtfs/pg pack smoke: ok'); \
		"

# 真实 PostgreSQL 17 三臂（managed / bound-full / bound-current-only）端到端：
# 共享 fixture parity、withTx 同事务提交/回滚、自动 SAVEPOINT 恢复与 Agent Bash 任务链。
# 需要 Docker（本地 Colima：DOCKER_HOST=unix://$HOME/.colima/default/docker.sock）。
test-sdk-pg-contract:
	@cargo build -q -p holtfs-cli --locked
	@cd sdk-pg && npm ci
	@cd sdk-pg && npm run build
	@cd sdk-pg && npm run test:pg

# 0026 Phase 1：零 FFI 纯 Python 薄客户端（holtfs-pg）。纯 Python、零原生编译；
# pyright strict + 离线单测，再构建 `py3-none-any` wheel 并在干净 venv 零编译安装。
test-sdk-py-pg:
	@cd sdk-py-pg && uv sync --group dev
	@cd sdk-py-pg && uv run pyright
	@cd sdk-py-pg && uv run pytest tests/test_unit.py tests/test_bash.py
	@$(MAKE) --no-print-directory sdk-py-pg-pack-smoke

sdk-py-pg-pack-smoke:
	@set -euo pipefail; \
		tmp="$$(mktemp -d)"; \
		cleanup() { rm -rf "$$tmp" "$(CURDIR)/sdk-py-pg/dist"; }; \
		trap cleanup EXIT; \
		cd sdk-py-pg; \
		rm -rf dist; \
		uv build --wheel >/dev/null; \
		wheel="dist/holtfs_pg-0.2.0-py3-none-any.whl"; \
		test -f "$$wheel"; \
		case "$$wheel" in \
			*-py3-none-any.whl) ;; \
			*) echo "wheel is not pure py3-none-any: $$wheel" >&2; exit 1 ;; \
		esac; \
		uv venv --python 3.12 "$$tmp/venv" >/dev/null; \
		uv pip install --python "$$tmp/venv/bin/python" --no-deps "$$wheel" >/dev/null; \
		"$$tmp/venv/bin/python" tests/package_smoke.py

# 真实 PostgreSQL 17 三臂（managed / bound-full / bound-current-only）端到端：
# 同时覆盖 psycopg 3 与 asyncpg 两个驱动（fixture parity、with_tx 同事务提交/回滚、
# 自动 SAVEPOINT 恢复、跨 workspace 归属门禁与 Agent Bash 任务链）。
# 需要 Docker（本地 Colima：DOCKER_HOST=unix://$HOME/.colima/default/docker.sock）。
test-sdk-py-pg-contract:
	@cargo build -q -p holtfs-cli --locked
	@cd sdk-py-pg && uv sync --group dev
	@cd sdk-py-pg && uv run pytest tests/test_pg_e2e.py -v

# 0026 Phase 2：零 FFI 纯 Go 薄客户端（`sdk-go-pg`）。`CGO_ENABLED=0` 下
# vet / 单测 / 四平台交叉编译；race 目标使用宿主机默认 cgo（竞态检测器需要）。
test-sdk-go-pg:
	@cd sdk-go-pg && CGO_ENABLED=0 go vet ./...
	@cd sdk-go-pg && go test -race -count=1 -skip '^TestPG17' ./...
	@cd sdk-go-pg && CGO_ENABLED=0 go test -count=1 -skip '^TestPG17' ./...
	@cd sdk-go-pg && GOOS=linux GOARCH=amd64 CGO_ENABLED=0 go build ./...
	@cd sdk-go-pg && GOOS=linux GOARCH=arm64 CGO_ENABLED=0 go build ./...
	@cd sdk-go-pg && GOOS=darwin GOARCH=arm64 CGO_ENABLED=0 go build ./...
	@cd sdk-go-pg && GOOS=windows GOARCH=amd64 CGO_ENABLED=0 go build ./...

# 真实 PostgreSQL 17 三臂（managed / bound-full / bound-current-only）端到端：
# 同时覆盖 pgx/v5（pgxpool + pgx.Tx）与 database/sql（pgx/v5/stdlib + sql.Tx），
# 验证 fixture parity、WithTx 同事务提交/回滚、自动 SAVEPOINT 恢复与 Agent Bash 链。
# 需要 Docker（本地 Colima：DOCKER_HOST=unix://$HOME/.colima/default/docker.sock）。
test-sdk-go-pg-contract:
	@cargo build -q -p holtfs-cli --locked
	@cd sdk-go-pg && CGO_ENABLED=0 go test -count=1 -v -run TestPG17 ./...

sdk-python-license-stage:
	@cp LICENSE-APACHE LICENSE-MIT THREAT_MODEL.md sdk-python/
	@cmp --silent LICENSE-APACHE sdk-python/LICENSE-APACHE
	@cmp --silent LICENSE-MIT sdk-python/LICENSE-MIT
	@cmp --silent THREAT_MODEL.md sdk-python/THREAT_MODEL.md

sdk-python-sync: sdk-python-license-stage
	@cd sdk-python && uv sync --locked --python 3.14

sdk-python-build: sdk-python-sync
	@cd sdk-python && uv run maturin develop --release --uv

test-sdk-python: sdk-python-build
	@cd sdk-python && uv run pyright
	@cd sdk-python && uv run python -X dev -m unittest discover -s tests -v

sdk-native-safety:
	@test "$$(grep -cE '^#!\[deny\(unsafe_code\)\]' crates/sdk-node/src/lib.rs)" = 1
	@test "$$(grep -cE '^#!\[forbid\(unsafe_code\)\]' crates/sdk-ffi/src/lib.rs)" = 1
	@test "$$(grep -cE '^#!\[forbid\(unsafe_code\)\]' crates/sdk-python/src/lib.rs)" = 1
	@if grep -rnE '\bunsafe[[:space:]]*(fn|[{]|impl|trait)|extern[[:space:]]+"C"|no_mangle|export_name' \
		crates/sdk-ffi/src crates/sdk-node/src crates/sdk-node/build.rs \
		crates/sdk-python/src crates/sdk-python/build.rs; then \
		echo 'handwritten native unsafe/ABI surface is forbidden' >&2; \
		exit 1; \
	fi

test-sdk: test-sdk-go test-sdk-node test-sdk-python sdk-native-safety

sdk-version-check:
	@test "$$(awk '/^version = / { gsub(/"/, "", $$3); print $$3; exit }' Cargo.toml)" = "$(SDK_VERSION)"
	@test "$$(node -p 'require("./sdk-node/package.json").version')" = "$(SDK_VERSION)"
	@test "$$(python3 -c 'import pathlib, tomllib; print(tomllib.loads(pathlib.Path("sdk-python/pyproject.toml").read_text())["project"]["version"])')" = "$(SDK_VERSION)"
	@if test -n "$$RELEASE_TAG"; then \
		test "$$RELEASE_TAG" = "v$(SDK_VERSION)"; \
		grep -qE '^## \[$(SDK_VERSION)\]' CHANGELOG.md; \
	fi

sdk-package-reset:
	@rm -rf -- "$(SDK_PACKAGE_OUT)"
	@mkdir -p "$(SDK_PACKAGE_OUT)"

package-cli package-sdk-go package-sdk-go-musl sdk-python-wheel sdk-python-wheel-musl sdk-python-sdist: | sdk-package-reset

package-sdk-go: sdk-go-generate
	@RUSTFLAGS='$(SDK_HOST_RUSTFLAGS)' CFLAGS='$(SDK_HOST_CFLAGS)' \
		CXXFLAGS='$(SDK_HOST_CFLAGS)' \
		cargo build -p holtfs-sdk-ffi --release --locked
	@mkdir -p "$(SDK_PACKAGE_OUT)"
	@package_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$package_root"' EXIT; \
		stage="$$package_root/holtfs-sdk-go-$(SDK_VERSION)"; \
		mkdir -p "$$stage" "$$stage/internal/native/linux_amd64_glibc" \
			"$$stage/sdk-contract"; \
		tar -C sdk-golang --exclude='./internal/native' -cf - . | tar -C "$$stage" -xf -; \
		cp sdk-contract/fixture-v1.json sdk-contract/README.md "$$stage/sdk-contract/"; \
		cp LICENSE-APACHE LICENSE-MIT THREAT_MODEL.md "$$stage/"; \
		cp "$(SDK_GO_RELEASE_LIBRARY)" \
			"$$stage/internal/native/linux_amd64_glibc/libholtfs_sdk_ffi.a"; \
		tar -C "$$package_root" -czf \
			"$(SDK_PACKAGE_OUT)/holtfs-sdk-go-$(SDK_VERSION)-linux-amd64-glibc.tar.gz" \
			"holtfs-sdk-go-$(SDK_VERSION)"

package-sdk-go-musl:
	@mkdir -p "$(SDK_PACKAGE_OUT)"
	@docker build --file sdk-golang/Dockerfile.musl-test --target package \
		--tag holtfs-sdk-go-musl-package:local .
	@package_container=$$(docker create holtfs-sdk-go-musl-package:local /unused); \
		trap 'docker rm --force "$$package_container" >/dev/null' EXIT; \
		docker cp \
			"$$package_container:/holtfs-sdk-go-$(SDK_VERSION)-linux-amd64-musl.tar.gz" \
			"$(SDK_PACKAGE_OUT)/holtfs-sdk-go-$(SDK_VERSION)-linux-amd64-musl.tar.gz"

package-cli:
	@RUSTFLAGS='$(SDK_HOST_RUSTFLAGS)' cargo build -p holtfs-cli --release --locked
	@mkdir -p "$(SDK_PACKAGE_OUT)"
	@package_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$package_root"' EXIT; \
		stage="$$package_root/holtfs-cli-$(SDK_VERSION)-linux-amd64-glibc"; \
		mkdir -p "$$stage/bin"; \
		cp "$(SDK_CLI_RELEASE)" "$$stage/bin/holtfs"; \
		cp LICENSE-APACHE LICENSE-MIT README.md THREAT_MODEL.md "$$stage/"; \
		tar -C "$$package_root" -czf \
			"$(SDK_PACKAGE_OUT)/holtfs-cli-$(SDK_VERSION)-linux-amd64-glibc.tar.gz" \
			"holtfs-cli-$(SDK_VERSION)-linux-amd64-glibc"

# Wheel repair patches the linked extension in place. Remove every hard link to
# that output so Cargo must relink before a repeated package build.
sdk-python-wheel: sdk-python-license-stage
	@mkdir -p "$(SDK_PACKAGE_OUT)"
	@docker run --rm --volume "$(CURDIR):/io" --entrypoint /bin/sh \
		"$(MATURIN_IMAGE)" -c \
		'if test -d /io/target/maturin-manylinux; then \
		 find /io/target/maturin-manylinux -type f -name lib_native.so -delete; fi'
	@docker run --rm --env CARGO_TARGET_DIR=/io/target/maturin-manylinux \
		--env 'RUSTFLAGS=$(SDK_CONTAINER_RUSTFLAGS)' \
		--volume "$(CURDIR):/io" --workdir /io/sdk-python \
		"$(MATURIN_IMAGE)" build --release --locked --out /io/target/sdk-packages

sdk-python-wheel-musl: sdk-python-license-stage
	@mkdir -p "$(SDK_PACKAGE_OUT)"
	@docker build --file sdk-python/Dockerfile.musllinux \
		--tag "$(MATURIN_MUSL_IMAGE)" .
	@docker run --rm --volume "$(CURDIR):/io" --entrypoint /bin/sh \
		"$(MATURIN_MUSL_IMAGE)" -c \
		'if test -d /io/target/maturin-musllinux; then \
		 find /io/target/maturin-musllinux -type f -name lib_native.so -delete; fi'
	@docker run --rm --env CARGO_TARGET_DIR=/io/target/maturin-musllinux \
		--env 'RUSTFLAGS=$(SDK_CONTAINER_RUSTFLAGS)' \
		--volume "$(CURDIR):/io" --workdir /io/sdk-python \
		"$(MATURIN_MUSL_IMAGE)" build --release --locked \
		--target x86_64-unknown-linux-musl --compatibility musllinux_1_2 \
		--out /io/target/sdk-packages

sdk-python-sdist: sdk-python-sync
	@mkdir -p "$(SDK_PACKAGE_OUT)"
	@cd sdk-python && uv build --sdist --out-dir "$(SDK_PACKAGE_OUT)"

package-sdk: sdk-version-check package-cli package-sdk-go package-sdk-go-musl sdk-node-build sdk-python-wheel sdk-python-wheel-musl sdk-python-sdist
	@mkdir -p "$(SDK_PACKAGE_OUT)"
	@node_stage_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$node_stage_root"' EXIT; \
		stage="$$node_stage_root/package"; \
		mkdir -p "$$stage"; \
		cp -R sdk-node/dist sdk-node/package.json sdk-node/README.md \
			sdk-node/holtfs-sdk-node.linux-x64-gnu.node "$$stage/"; \
		cp LICENSE-APACHE LICENSE-MIT THREAT_MODEL.md "$$stage/"; \
		cd "$$stage"; \
		npm pack --pack-destination "$(SDK_PACKAGE_OUT)"
	@$(MAKE) --no-print-directory sdk-artifact-audit
	@cd "$(SDK_PACKAGE_OUT)" && sha256sum *.tar.gz *.tgz *.whl ARTIFACTS.tsv > SHA256SUMS

sdk-artifact-audit:
	@set -eu; \
		cd "$(SDK_PACKAGE_OUT)"; \
		printf 'artifact\tsha256\tcompressed_bytes\tarchive_bytes\tfile_type\n' > ARTIFACTS.tsv; \
		for artifact in *.tar.gz *.tgz *.whl; do \
			compressed=$$(stat -c '%s' "$$artifact"); \
			case "$$artifact" in \
				*.whl) archive=$$(unzip -l "$$artifact" | awk 'END { print $$1 }') ;; \
				*) archive=$$(gzip -cd "$$artifact" | wc -c | tr -d ' ') ;; \
			esac; \
			digest=$$(sha256sum "$$artifact" | awk '{ print $$1 }'); \
			kind=$$(file --brief "$$artifact" | tr '\t' ' '); \
			printf '%s\t%s\t%s\t%s\t%s\n' \
				"$$artifact" "$$digest" "$$compressed" "$$archive" "$$kind" \
				>> ARTIFACTS.tsv; \
		done
	@set -eu; \
		audit_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$audit_root"' EXIT; \
		native_manifest="$$audit_root/native-files"; \
		cli_root="$$audit_root/cli"; \
		mkdir -p "$$cli_root"; \
		tar -C "$$cli_root" -xzf \
			"$(SDK_PACKAGE_OUT)/holtfs-cli-$(SDK_VERSION)-linux-amd64-glibc.tar.gz"; \
		cli_native=$$(find "$$cli_root" -type f -name holtfs -print -quit); \
		test -n "$$cli_native"; \
		printf '%s\n' "$$cli_native" > "$$native_manifest"; \
		tar -C "$$audit_root" -xzf "$(SDK_PACKAGE_OUT)/holtfs-sdk-$(SDK_VERSION).tgz"; \
		test -f "$$audit_root/package/LICENSE-APACHE"; \
		test -f "$$audit_root/package/LICENSE-MIT"; \
		test -f "$$audit_root/package/THREAT_MODEL.md"; \
		tar -tzf "$(SDK_PACKAGE_OUT)/holtfs-$(SDK_VERSION).tar.gz" | \
			grep -qE '/LICENSE-APACHE$$'; \
		tar -tzf "$(SDK_PACKAGE_OUT)/holtfs-$(SDK_VERSION).tar.gz" | \
			grep -qE '/LICENSE-MIT$$'; \
		tar -tzf "$(SDK_PACKAGE_OUT)/holtfs-$(SDK_VERSION).tar.gz" | \
			grep -qE '/THREAT_MODEL.md$$'; \
		node_addon=$$(find "$$audit_root" -type f -name '*.node' -print -quit); \
		test -n "$$node_addon"; \
		printf '%s\n' "$$node_addon" >> "$$native_manifest"; \
		file "$$node_addon" | grep -qE 'x86-64.*dynamically linked.*stripped'; \
		node_exports=$$(nm -D --defined-only "$$node_addon" | awk '{ print $$3 }'); \
		printf '%s\n' "$$node_exports" | grep -qE '^napi_register_module_v1$$'; \
		test "$$(readelf --version-info "$$node_addon" | \
			grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -1)" = 'GLIBC_2.30'; \
		node_invalid=$$(printf '%s\n' "$$node_exports" | \
			grep -vE '^(napi_register_module_v1|crc_fast_[a-z0-9_]+)$$' || true); \
		test -z "$$node_invalid"; \
		for wheel in "$(SDK_PACKAGE_OUT)"/*.whl; do \
			wheel_root="$$audit_root/$$(basename "$$wheel" .whl)"; \
			mkdir -p "$$wheel_root"; \
			unzip -q "$$wheel" -d "$$wheel_root"; \
			test -n "$$(find "$$wheel_root" -type f -path '*/licenses/LICENSE-APACHE' -print -quit)"; \
			test -n "$$(find "$$wheel_root" -type f -path '*/licenses/LICENSE-MIT' -print -quit)"; \
			test -n "$$(find "$$wheel_root" -type f -path '*/licenses/THREAT_MODEL.md' -print -quit)"; \
			python_native=$$(find "$$wheel_root" -type f -name '_native*.so' -print -quit); \
			test -n "$$python_native"; \
			find "$$wheel_root" -type f \( -name '*.so' -o -name '*.so.*' \) \
				-print >> "$$native_manifest"; \
			file "$$python_native" | grep -qE 'x86-64.*dynamically linked.*stripped'; \
			python_exports=$$(nm -D --defined-only "$$python_native" | awk '{ print $$3 }'); \
			test "$$python_exports" = 'PyInit__native'; \
		done; \
		for archive in "$(SDK_PACKAGE_OUT)"/holtfs-sdk-go-*.tar.gz; do \
			go_root="$$audit_root/$$(basename "$$archive" .tar.gz)"; \
			mkdir -p "$$go_root"; \
			tar -C "$$go_root" -xzf "$$archive"; \
			go_native=$$(find "$$go_root" -type f -name 'libholtfs_sdk_ffi.a' -print -quit); \
			test -n "$$go_native"; \
			printf '%s\n' "$$go_native" >> "$$native_manifest"; \
			nm --defined-only "$$go_native" 2>/dev/null | awk '{ print $$3 }' | \
				grep -qE '^uniffi_holtfs_sdk_ffi_fn_method_holtfsbridge_open$$'; \
			test -f "$$go_root/holtfs-sdk-go-$(SDK_VERSION)/THREAT_MODEL.md"; \
		done; \
		leaks=""; \
		while IFS= read -r native_file; do \
			match=$$(strings "$$native_file" 2>/dev/null | \
				grep -m1 -E '^/(home|Users|root|io|source)/|^/usr/local/(cargo|rustup)/|database-secret|storage-secret|test-only bridge' \
				|| true); \
			if [ -n "$$match" ]; then \
				leaks="$$leaks$$native_file -> $$match"$$'\n'; \
			fi; \
		done < "$$native_manifest"; \
		if [ -n "$$leaks" ]; then \
			printf 'release native artifact contains a build path, test hook, or fixture secret:\n%s' \
				"$$leaks" >&2; \
			exit 1; \
		fi

test-package-sdk: package-sdk
	@package_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$package_root"' EXIT; \
		tar -C "$$package_root" -xzf \
			"$(SDK_PACKAGE_OUT)/holtfs-cli-$(SDK_VERSION)-linux-amd64-glibc.tar.gz"; \
		"$$package_root/holtfs-cli-$(SDK_VERSION)-linux-amd64-glibc/bin/holtfs" --version
	@package_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$package_root"' EXIT; \
		tar -C "$$package_root" -xzf \
			"$(SDK_PACKAGE_OUT)/holtfs-sdk-go-$(SDK_VERSION)-linux-amd64-glibc.tar.gz"; \
		cd "$$package_root/holtfs-sdk-go-$(SDK_VERSION)"; \
		CGO_ENABLED=1 go test -race ./...
	@docker run --rm \
		--volume "$(SDK_PACKAGE_OUT):/packages:ro" \
		"$(PYTHON_MUSL_SMOKE_IMAGE)" /bin/sh -c \
		'apk add --no-cache gcc go musl-dev >/dev/null && \
		 mkdir -p /tmp/go-sdk && \
		 tar -C /tmp/go-sdk -xzf /packages/holtfs-sdk-go-$(SDK_VERSION)-linux-amd64-musl.tar.gz && \
		 cd /tmp/go-sdk/holtfs-sdk-go-$(SDK_VERSION) && \
		 CGO_ENABLED=1 go test -race -tags holtfs_musl ./...'
	@consumer_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$consumer_root"' EXIT; \
		cd "$$consumer_root"; \
		npm init --yes >/dev/null; \
		npm install "$(SDK_PACKAGE_OUT)/holtfs-sdk-$(SDK_VERSION).tgz" >/dev/null; \
		cp "$(CURDIR)/sdk-node/test/package-smoke.cjs" .; \
		node package-smoke.cjs
	@venv_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$venv_root"' EXIT; \
		wheel_path=$$(find "$(SDK_PACKAGE_OUT)" -maxdepth 1 \
			-name 'holtfs-$(SDK_VERSION)-cp310-abi3-manylinux_2_28_x86_64.whl' -print -quit); \
		test -n "$$wheel_path"; \
		uv venv --python 3.14 "$$venv_root/venv" >/dev/null; \
		UV_OFFLINE=1 uv pip install --python "$$venv_root/venv/bin/python" "$$wheel_path" >/dev/null; \
		"$$venv_root/venv/bin/python" sdk-python/tests/package_smoke.py
	@sdist_wheel_root=$$(mktemp -d); \
		trap 'rm -rf -- "$$sdist_wheel_root"' EXIT; \
		uv build --wheel "$(SDK_PACKAGE_OUT)/holtfs-$(SDK_VERSION).tar.gz" \
			--out-dir "$$sdist_wheel_root" >/dev/null; \
		test -n "$$(find "$$sdist_wheel_root" -maxdepth 1 -name 'holtfs-*.whl' -print -quit)"
	@docker run --rm \
		--volume "$(SDK_PACKAGE_OUT):/packages:ro" \
		--volume "$(CURDIR)/sdk-python/tests/package_smoke.py:/package_smoke.py:ro" \
		"$(PYTHON_MUSL_SMOKE_IMAGE)" /bin/sh -c \
		'python -m venv /tmp/venv && \
		 /tmp/venv/bin/pip install --no-index --find-links=/packages holtfs==$(SDK_VERSION) >/dev/null && \
		 /tmp/venv/bin/python /package_smoke.py'

.PHONY: build check test test-contract example-legacy-adoption fmt fmt-check clippy clippy-strict doc audit deny typos error-redaction-lint run changelog prepare-release release sdk-go-generate sdk-generate sdk-go-check-generated sdk-check-generated sdk-go-native-dev test-sdk-go test-sdk-go-musl test-sdk-go-contract test-sdk-node-docker test-sdk-node-contract sdk-node-install sdk-node-build test-sdk-node sdk-python-license-stage sdk-python-sync sdk-python-build test-sdk-python sdk-native-safety test-sdk sdk-version-check sdk-package-reset package-cli package-sdk-go package-sdk-go-musl sdk-python-wheel sdk-python-wheel-musl sdk-python-sdist package-sdk sdk-artifact-audit test-package-sdk
