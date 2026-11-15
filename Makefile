# Dev workflow. Needs cargo (rustup) and node >= 22.18 on PATH (`nix-shell` provides node; see shell.nix).
# Production builds are default.nix, which does not use this file.
#
#   make dev     Rust server (plain HTTP :8080, data build/dev-data/) + Vite (HMR :5173, proxies /api incl. the sync
#                WebSocket, and /text). Open http://localhost:5173
#   make serve   production-like: release server serving the built client + text on http://localhost:8080
#   make test    all tests (Rust + TS)        make check   fmt, clippy, typecheck
#   make audit   known vulnerabilities in Rust and npm dependencies (cargo-audit is installed into build/tools)
#   make nix     nix-build default.nix        make clean   remove build outputs
#   make pages   offline-only static site (no server; data stays in the browser) in build/pages/, as deployed to
#                GitHub Pages by .github/workflows/pages.yml;   make pages-serve  previews it on :8000
#   make cloudflare-dev     the Cloudflare deployment run locally by wrangler (Worker + D1 + Durable Objects, data in
#                           crates/cloudflare/.wrangler/) on http://localhost:8787
#   make cloudflare-test    end-to-end tests of it (wrangler dev, throwaway state, fake Google)
#   make cloudflare-qa      deploy the QA copy to its workers.dev address (own data; one-time setup in README.md)
#   make cloudflare-deploy  deploy production to its custom domain (one-time setup in README.md)

SHELL := bash
# Every text (crates/text-build SOURCES) in build/text/<text_id>/, listed in build/text/texts.json.
TEXT := build/text/texts.json
SERVER_ADDR ?= 127.0.0.1:8080
NPM := npm
# Data directories; a pre-spaces database (build/dev.db, build/serve.db) is imported once if it exists.
DEV_DATA := --data build/dev-data $(if $(wildcard build/dev.db),--migrate-from build/dev.db)
SERVE_DATA := --data build/serve-data $(if $(wildcard build/serve.db),--migrate-from build/serve.db)

.PHONY: audit dev dev-server dev-client serve build client server text test test-rust test-ts check fmt nix clean node-check pages pages-serve \
  cloudflare-assets cloudflare-dev cloudflare-deploy cloudflare-qa cloudflare-test

# Ctrl-C (or either process ending) stops both. The trap clears itself first: `kill 0` signals this shell too, and a
# trap that ran again on that TERM recursed until bash 5 crashed (a segfault that left the server or Vite running).
dev: $(TEXT) node_modules/.installed
	@echo "==> http://localhost:5173  (API/text served by the Rust dev server on $(SERVER_ADDR))"
	@trap 'trap - INT TERM EXIT; kill 0' INT TERM EXIT; \
	  cargo run -q -p server -- --addr $(SERVER_ADDR) --text build/text $(DEV_DATA) & \
	  BACKEND=http://$(SERVER_ADDR) $(NPM) run -w @bible-tags/app dev & \
	  wait

dev-server: $(TEXT)
	cargo run -p server -- --addr $(SERVER_ADDR) --text build/text $(DEV_DATA)

dev-client: node_modules/.installed
	BACKEND=http://$(SERVER_ADDR) $(NPM) run -w @bible-tags/app dev

serve: build
	@echo "==> http://$(SERVER_ADDR)"
	./target/release/bible-tags-server --addr $(SERVER_ADDR) --text build/text $(SERVE_DATA) --static packages/app/dist

build: client server $(TEXT)

client: node_modules/.installed
	$(NPM) run -w @bible-tags/app build

server:
	cargo build --release -p server

# Text artifacts are rebuilt only when a source text or the tokenizer changes.
text: $(TEXT)
$(TEXT): $(wildcard data/source/*/*.usfm) $(wildcard crates/text-build/src/*.rs) $(wildcard fixtures/text/*.golden.json)
	rm -rf build/text
	cargo run -q -p text-build --release

node_modules/.installed: package.json package-lock.json packages/app/package.json packages/scripture/package.json | node-check
	$(NPM) ci
	@touch $@

node-check:
	@command -v node >/dev/null || { echo "node not found: run 'nix-shell' (shell.nix) or 'nix-env -iA nixpkgs.nodejs_22'"; exit 1; }

test: test-rust test-ts

test-rust:
	cargo test

test-ts: $(TEXT) node_modules/.installed
	cd packages/scripture && node --test "test/*.test.ts"

check: node_modules/.installed
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo clippy -p cloudflare --target wasm32-unknown-unknown -- -D warnings
	npx tsc -p packages/scripture/tsconfig.json
	npx tsc -p packages/app/tsconfig.json

CARGO_AUDIT := build/tools/bin/cargo-audit

$(CARGO_AUDIT):
	cargo install --locked cargo-audit --root build/tools

audit: $(CARGO_AUDIT) node_modules/.installed
	$(CARGO_AUDIT) audit
	$(NPM) audit

fmt:
	cargo fmt

nix:
	nix-build default.nix -A app --argstr commit "$$(git rev-parse HEAD)" --argstr committedAt "$$(git log -1 --format=%cI)"

# Static, server-less build: the client in local mode (VITE_SYNC=local, relative paths) + the text artifacts of texts
# no license limits (a limited text's book files must never be published whole).
pages: $(TEXT) node_modules/.installed
	rm -rf build/pages
	VITE_SYNC=local VITE_BASE=./ $(NPM) run -w @bible-tags/app build -- --outDir ../../build/pages --emptyOutDir
	node scripts/public-texts.mjs build/text build/pages/text # not texts a license limits (they need a server)
	touch build/pages/.nojekyll

pages-serve: pages
	@echo "==> http://127.0.0.1:8000"
	python3 -m http.server 8000 --bind 127.0.0.1 --directory build/pages

# Cloudflare: Workers Static Assets serve the client (server mode) + text; wrangler builds the Worker with
# worker-build (installed into build/tools). wrangler comes from nix (shell.nix) or `npm i -g wrangler`.
CF_ASSETS := build/cloudflare/assets
WORKER_BUILD := build/tools/bin/worker-build
WRANGLER := cd crates/cloudflare && PATH="$(CURDIR)/build/tools/bin:$$PATH" wrangler

cloudflare-assets: $(TEXT) node_modules/.installed
	node scripts/check-limited-routes.mjs build/text/texts.json crates/cloudflare/wrangler.toml
	rm -rf $(CF_ASSETS)
	$(NPM) run -w @bible-tags/app build -- --outDir ../../$(CF_ASSETS) --emptyOutDir
	cp -R build/text $(CF_ASSETS)/text
	cp crates/cloudflare/_headers $(CF_ASSETS)/_headers

$(WORKER_BUILD):
	cargo install --locked worker-build@0.8.7 --root build/tools

cloudflare-dev: cloudflare-assets $(WORKER_BUILD)
	$(WRANGLER) d1 migrations apply ACCOUNTS --local
	$(WRANGLER) dev --ip 127.0.0.1

# End-to-end: wrangler dev with throwaway state + a fake Google (crates/cloudflare/test/run.sh).
cloudflare-test: cloudflare-assets $(WORKER_BUILD)
	PATH="$(CURDIR)/build/tools/bin:$$PATH" crates/cloudflare/test/run.sh

cloudflare-qa: cloudflare-assets $(WORKER_BUILD)
	$(WRANGLER) d1 migrations apply ACCOUNTS --remote --env qa
	$(WRANGLER) deploy --env qa

# Production serves only its custom domain (wrangler.toml `routes`), so refuse until one is set.
cloudflare-deploy: cloudflare-assets $(WORKER_BUILD)
	@grep -q '^routes' crates/cloudflare/wrangler.toml || { echo "Set production's domain (routes) in crates/cloudflare/wrangler.toml first; for QA use make cloudflare-qa"; exit 1; }
	$(WRANGLER) d1 migrations apply ACCOUNTS --remote
	$(WRANGLER) deploy

clean:
	rm -rf build packages/app/dist result
