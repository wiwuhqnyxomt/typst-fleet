# Fleet multi-version build orchestration.
#
# The fleet core pins one typst release per build (seven typst-family
# crates must move in lockstep). This Makefile builds ANY supported
# release from the SAME core/src via a generated package overlay:
#
#   versions/<v>/Cargo.toml   core/Cargo.toml with the typst-family
#                             versions rewritten to =<v>
#   versions/<v>/src          symlink -> ../../core/src (single source
#                             of truth; no code copies)
#   versions/<v>/target       private CARGO_TARGET_DIR per version (dep
#                             versions don't unify across target dirs,
#                             and this keeps core/'s 0.15.1 cache warm)
#   versions/<v>/pkg          wasm-bindgen output: typst_fleet_core.js +
#                             typst_fleet_core_bg.wasm (unchanged names,
#                             so any build is drop-in deployable)
#
# The DEFAULT_VERSION builds directly in core/ so its existing target
# cache and pkg/ stay authoritative.
#
# Typical flow:
#   make list                        # supported typst releases
#   make core VERSION=0.15.0         # build one version (cached)
#   make core-all                    # build every supported version
#   make deploy-core VERSION=0.15.0  # install into the clone tree
#   make ci                          # push HEAD, build + bench on GitHub
#                                    # Actions, follow the run
#   make ci-pull                     # install the run's core into core/pkg
#   make deploy-platform             # install core/pkg + runtime into
#                                    # typst-platform's editor assets
#   make deploy                      # full pipeline (worker + registry
#                                    # patches) via typst-wasm's script
#
# wasm-opt can be skipped per build with FLEET_SKIP_WASM_OPT=1.

DEFAULT_VERSION := 0.15.1
SUPPORTED_VERSIONS := 0.15.1 0.15.0 0.14.2 0.14.1 0.14.0 0.13.1 0.13.0 0.12.0 0.11.1 0.11.0 0.10.0

VERSION ?= $(DEFAULT_VERSION)
# SIMD=1 builds with +simd128 (wasm fixed-width SIMD): universal browser
# support since Safari 16.4 (2023), unlocks tiny-skia's wasm SIMD
# pipelines (alpha blend/blur) and LLVM autovectorization on the
# render/PNG hot paths. Flavor tag keeps flavors in separate build dirs
# so the baseline cache stays intact: VERSION=0.15.1 SIMD=1 builds in
# versions/0.15.1-simd/, never touching core/.
SIMD ?= 0
VKEY = $(VERSION)$(if $(filter 1,$(SIMD)),-simd)
TW_ASSETS ?= $(CURDIR)/deploy/tw
FLEET_ASSETS := $(TW_ASSETS)/../tw-fleet
TW_REPO ?= $(HOME)/Downloads/typst-wasm
# typst-platform's editor: the fleet core + runtime it serves.
PLATFORM ?= $(HOME)/Downloads/typst-editor/typst-platform
FLEET_DIR := $(PLATFORM)/packages/frontend/public/assets/tw-fleet
FLEET_HTML := $(PLATFORM)/packages/frontend/index.html

# Feature flags mirror rustc's wasm32 defaults (same as
# deploy-fleet-clone.sh): bulk-memory passive segments + single-threaded
# atomics, which browsers permit without cross-origin isolation.
OPT_FLAGS := --enable-bulk-memory --enable-sign-ext --enable-mutable-globals --enable-nontrapping-float-to-int --enable-threads --enable-simd

# Use `nix develop` when Nix is available (CI / NixOS), otherwise run
# directly with the local Rust nightly + binaryen/wasm-tools toolchain.
HAS_NIX := $(shell command -v nix 2>/dev/null)
ifdef HAS_NIX
NIX := nix develop $(CURDIR) -c bash -c
else
NIX := PATH="$(HOME)/.cargo/bin:/opt/homebrew/opt/rustup/bin:/opt/homebrew/bin:/usr/local/bin:$$PATH" RUSTUP_TOOLCHAIN=nightly bash -c
endif

# GitHub repo + run for the current commit (the run is empty until the
# ci workflow has picked the commit up). `owner/repo` comes from origin.
REPO ?= $(shell git config --get remote.origin.url 2>/dev/null | sed -E -e 's|^git@github\.com:||' -e 's|^https?://github\.com/||' -e 's|\.git$$||')
SHA ?= $(shell git rev-parse HEAD)
RUN ?= $(shell gh run list --repo $(REPO) --commit $(SHA) --limit 1 --json databaseId -q '.[0].databaseId' 2>/dev/null)

.PHONY: list core core-all deploy-core deploy clean clean-all
.PHONY: ci ci-watch ci-status ci-pull deploy-platform smoke smoke-headless bench

list:
	@echo "default version: $(DEFAULT_VERSION)"
	@echo "supported versions: $(SUPPORTED_VERSIONS)"
	@echo "built versions:"; for v in $(SUPPORTED_VERSIONS); do \
	  if [ -f versions/$$v/pkg/typst_fleet_core_bg.wasm ]; then \
	    echo "  $$v  $$(du -h versions/$$v/pkg/typst_fleet_core_bg.wasm | cut -f1)"; \
	  elif [ $$v = $(DEFAULT_VERSION) ] && [ -f core/pkg/typst_fleet_core_bg.wasm ]; then \
	    echo "  $$v  $$(du -h core/pkg/typst_fleet_core_bg.wasm | cut -f1) (core/)"; \
	  else echo "  $$v  (not built)"; fi; done; \
	for d in versions/*-simd; do \
	  [ -d "$$d" ] || continue; \
	  f="$$d/pkg/typst_fleet_core_bg.wasm"; [ -f "$$f" ] && echo "  $${d#versions/}  $$(du -h "$$f" | cut -f1) (simd flavor)"; \
	done

# The default version builds in core/ (authoritative cache + pkg/);
# every other version gets a generated overlay in versions/<v>/.
define builddir_for
$(if $(filter $(DEFAULT_VERSION),$(1)),core,versions/$(1))
endef

define features_for
$(if $(filter 0.14.%,$(1)), --no-default-features --features html$(comma)timing$(comma)typst_0_14)$(if $(filter 0.13.%,$(1)), --no-default-features --features html$(comma)timing$(comma)typst_0_13)$(if $(filter 0.12.%,$(1)), --no-default-features --features timing$(comma)typst_0_12)$(if $(filter 0.11.%,$(1)), --no-default-features --features timing$(comma)typst_0_11)$(if $(filter 0.10.%,$(1)), --no-default-features --features typst_0_10)
endef
comma := ,

# Generate the overlay manifest for a non-default version. The typst-family
# crates pin to the requested release; typst-ide keeps its hand-pinned
# =0.15.0 for 0.15.1 and follows the target version everywhere else.
# 0.10.x pulls from github.com/typst/typst tag v<version> with comemo 0.3.1.
versions/%/Cargo.toml: core/Cargo.toml
	@mkdir -p $(dir $@).cargo && V='$*' && BASE=$${V%-simd} && \
	case "$$BASE" in \
	  0.10.*) \
	    sed -E "s/^typst(-render|-pdf|-svg|-ide)? = \"[^\"]+\"/typst\1 = { git = \"https:\/\/github.com\/typst\/typst\", tag = \"v$$BASE\" }/" $< | \
	    sed -E 's/^comemo = .*$$/comemo = { version = "0.3.1", optional = true }/' > $@ ;; \
	  *) \
	    sed -E "s/^typst(-render|-pdf|-svg)? = \"[^\"]+\"/typst\1 = \"=$$BASE\"/" $< > $@ && \
	    sed -i.bak -E "s/^(typst-timing = \{ version = )\"[^\"]+\"/\1\"=$$BASE\"/" $@ && rm -f $@.bak && \
	    if [ "$$BASE" != "$(DEFAULT_VERSION)" ]; then \
	      sed -i.bak -E "s/^typst-ide = \"[^\"]+\"/typst-ide = \"=$$BASE\"/" $@ && rm -f $@.bak; \
	    fi && \
	    case "$$BASE" in \
	      0.15.*) \
	        sed -i.bak -E "s/^(typst-(layout|html) = \{ version = )\"[^\"]+\"/\1\"=$$BASE\"/" $@ && rm -f $@.bak ;; \
	      0.14.*|0.13.*) \
	        sed -i.bak -E "s/^(typst-html = \{ version = )\"[^\"]+\"/\1\"=$$BASE\"/" $@ && rm -f $@.bak ;; \
	    esac ;; \
	esac && \
	cp core/.cargo/config.toml $(dir $@).cargo/config.toml && \
	if [ "$$V" != "$$BASE" ]; then \
	  sed -i.bak 's/+mutable-globals"/+mutable-globals,+simd128"/' $(dir $@).cargo/config.toml && rm -f $(dir $@).cargo/config.toml.bak; \
	fi && \
	ln -sfn ../../core/src $(dir $@)src && \
	echo "overlay ready: $@ (flavor $$V, typst $$BASE, src -> ../../core/src)"

# Build one version: cargo (wasm32, release+LTO) -> wasm-bindgen
# (web glue) -> binaryen -Oz. Each step is fallible/loud; nothing is
# installed until deploy-core.
core:
	$(eval BUILDDIR := $(call builddir_for,$(VKEY)))
ifeq ($(VKEY),$(DEFAULT_VERSION))
	@echo "== core $(VERSION): building in core/ (shared cache)"
else
	@echo "== core $(VKEY): building overlay in versions/$(VKEY)"
	@$(MAKE) --no-print-directory versions/$(VKEY)/Cargo.toml
endif
	cd $(BUILDDIR) && $(NIX) "CARGO_TARGET_DIR=target cargo build --release --target wasm32-unknown-unknown$(call features_for,$(VERSION))"
	cd $(BUILDDIR) && $(NIX) "wasm-bindgen --target web target/wasm32-unknown-unknown/release/typst_fleet_core.wasm --out-dir pkg"
	@cd $(BUILDDIR) && $(NIX) "wasm-tools print pkg/typst_fleet_core_bg.wasm | head -500 | grep -q 'shared'" \
	  || { echo "VERIFY FAILED: memory not shared — the overlay is missing core/.cargo/config.toml (+atomics, --shared-memory). Refusing to continue."; exit 1; }
	@echo "   verify: shared imported memory ok"
	@if [ "${FLEET_SKIP_WASM_OPT:-0}" = "1" ]; then \
	  echo "   wasm-opt skipped (FLEET_SKIP_WASM_OPT=1)"; \
	else \
	  cd $(BUILDDIR) && \
	  if command -v wasm-opt >/dev/null 2>&1; then \
	    wasm-opt -Oz $(OPT_FLAGS) pkg/typst_fleet_core_bg.wasm -o pkg/typst_fleet_core_bg.wasm.opt && mv pkg/typst_fleet_core_bg.wasm.opt pkg/typst_fleet_core_bg.wasm; \
	  else \
	    nix shell nixpkgs#binaryen -c wasm-opt -Oz $(OPT_FLAGS) pkg/typst_fleet_core_bg.wasm -o pkg/typst_fleet_core_bg.wasm.opt && mv pkg/typst_fleet_core_bg.wasm.opt pkg/typst_fleet_core_bg.wasm; \
	  fi && echo "   optimized: $$(du -h pkg/typst_fleet_core_bg.wasm | cut -f1)"; \
	fi
	@echo "== done: $(BUILDDIR)/pkg/"

core-all:
	@for v in $(SUPPORTED_VERSIONS); do \
	  $(MAKE) --no-print-directory core VERSION=$$v || exit 1; \
	done

# Install one version's pkg into the clone tree: as the ACTIVE fleet
# core (tw-fleet/typst_fleet_core.*) — the engine worker imports the
# glue by a fixed sibling name, so the clone serves one fleet version
# at a time — and archived under tw-fleet/versions/<v>/ for instant
# switching. The runtime's module cache keys on content-length/ETag, so
# a swapped core invalidates cleanly with no stale-cache hazard.
deploy-core:
	@test -f $(call builddir_for,$(VKEY))/pkg/typst_fleet_core_bg.wasm \
	  || { echo "not built: make core VERSION=$(VERSION)$(if $(filter 1,$(SIMD)), SIMD=1)"; exit 1; }
	mkdir -p $(FLEET_ASSETS)/versions/$(VKEY)
	install -m 644 $(call builddir_for,$(VKEY))/pkg/typst_fleet_core.js \
	             $(call builddir_for,$(VKEY))/pkg/typst_fleet_core_bg.wasm \
	             $(FLEET_ASSETS)/versions/$(VKEY)/
	install -m 644 $(call builddir_for,$(VKEY))/pkg/typst_fleet_core.js \
	             $(call builddir_for,$(VKEY))/pkg/typst_fleet_core_bg.wasm \
	             $(FLEET_ASSETS)/
	@echo "== deployed fleet core $(VKEY) -> $(FLEET_ASSETS) (active)"
	@echo "   note: the compat worker keeps its baked default; version-specific"
	@echo "   wiring (registry fleetCore=... per compiler version) is a separate change"

# Build off-machine: GitHub Actions runs `make core` (nix toolchain),
# then the smoke + bench jobs against that exact artifact. `make ci`
# pushes HEAD and follows the run to its end (non-zero exit on failure).
ci:
	git push -u origin HEAD
	@$(MAKE) --no-print-directory ci-watch

# GitHub registers a run a few seconds after the push: poll until the
# run for HEAD exists, then follow it.
ci-watch:
	@for i in $$(seq 1 40); do \
	  run=$$(gh run list --repo $(REPO) --commit $(SHA) --limit 1 --json databaseId -q '.[0].databaseId' 2>/dev/null); \
	  [ -n "$$run" ] && break; sleep 3; \
	done; \
	[ -n "$$run" ] || { echo "no run for $(SHA) — is the workflow enabled?"; exit 1; }; \
	gh run watch $$run --repo $(REPO) --exit-status --interval 10

ci-status:
	@gh run list --repo $(REPO) --limit 5

# Pull all built version packages for HEAD's CI run into core/pkg (default)
# and versions/<v>/pkg.
ci-pull:
	@test -n "$(RUN)" || { echo "no run for $(SHA) — make ci first"; exit 1; }
	@for v in $(SUPPORTED_VERSIONS); do \
	  dest=$$(if [ "$$v" = "$(DEFAULT_VERSION)" ]; then echo "core/pkg"; else echo "versions/$$v/pkg"; fi); \
	  rm -rf "$$dest.ci" && \
	  gh run download $(RUN) --repo $(REPO) -n "core-pkg-$$v" -D "$$dest.ci" && \
	  rm -rf "$$dest" && mkdir -p "$$(dirname "$$dest")" && mv "$$dest.ci" "$$dest" && \
	  echo "== installed $$v (run $(RUN)) -> $$dest: $$(du -h "$$dest/typst_fleet_core_bg.wasm" | cut -f1)"; \
	done

# Install all built cores + worker runtime into typst-platform's editor
# assets, and pin tw-fleet-rev to the default wasm's hash.
deploy-platform:
	@test -f core/pkg/typst_fleet_core_bg.wasm || { echo "not built: make ci-pull (or make core)"; exit 1; }
	@test -d $(FLEET_DIR) || { echo "platform not found: $(FLEET_DIR)"; exit 1; }
	@grep -q '<meta name="tw-fleet-rev" content="' $(FLEET_HTML) || \
		{ echo "no tw-fleet-rev meta in $(FLEET_HTML): a deployed core would stay cached"; exit 1; }
	install -m 644 core/pkg/typst_fleet_core.js core/pkg/typst_fleet_core_bg.wasm \
	             binder/engine-worker.js binder/acceptor.js $(FLEET_DIR)/
	@for v in $(SUPPORTED_VERSIONS); do \
	  [ "$$v" != "$(DEFAULT_VERSION)" ] || continue; \
	  src="versions/$$v/pkg"; \
	  [ -f "$$src/typst_fleet_core_bg.wasm" ] || continue; \
	  mkdir -p "$(FLEET_DIR)/versions/$$v" && \
	  install -m 644 "$$src/typst_fleet_core.js" "$$src/typst_fleet_core_bg.wasm" "$(FLEET_DIR)/versions/$$v/" && \
	  echo "   installed version $$v"; \
	done
	@rev=$$(shasum -a 256 core/pkg/typst_fleet_core_bg.wasm | cut -c1-12); \
	sed -i.bak -E 's|(<meta name="tw-fleet-rev" content=")[^"]*(")|\1'$$rev'\2|' $(FLEET_HTML) && rm -f $(FLEET_HTML).bak; \
	echo "== deployed cores + runtime (rev $$rev) -> $(FLEET_DIR)"

# Local checks against core/pkg (no browser needed for the headless one).
smoke:
	node --experimental-strip-types bench/smoke.mts

smoke-headless:
	deno run --no-lock --allow-net --allow-import --allow-run --allow-env bench/headless.mjs

bench:
	node --experimental-strip-types bench/run.mts

# Full pipeline from the typst-wasm side: compat worker build, wasm-opt,
# asset install, app-bundle registry patches. Uses core/pkg by default;
# point FLEET_CORE_SRC at versions/<v>/pkg to ship an overlay build.
deploy:
	cd $(TW_REPO) && nix develop $(TW_REPO) -c bash packages/typst-wasm/scripts/deploy-fleet-clone.sh $(TW_ASSETS) ${FLEET_CORE_SRC:-}

clean:
ifeq ($(VERSION),$(DEFAULT_VERSION))
	rm -rf core/target core/pkg
else
	rm -rf versions/$(VERSION)
endif
	@echo "== cleaned $(VERSION)"

clean-all:
	rm -rf core/target core/pkg core/pkg-o3 versions
	@echo "== cleaned all versions"
