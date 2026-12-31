SHELL := bash

# What `mcyenc --version` prints. A release sets it to its tag
# (.github/workflows/release.yml); here it is what git says about the
# checkout.
VERSION ?= $(shell git describe --tags --always --dirty 2>/dev/null)

# Files the coverage does not count: the tests themselves, and main.rs, which
# only sets up the terminal.
COVERAGE_IGNORE := (^|/)tests/|(^|/)src/main\.rs$$


.PHONY: all
all:


.PHONY: build
build:
	MCYENC_VERSION='$(VERSION)' cargo build --release --locked


.PHONY: fmt lint
fmt:
	cargo fmt --check

lint:
	cargo clippy --all-targets --locked -- -D warnings


# A test that needs 7zz or par2 skips without it, naming the package to
# install.
.PHONY: test cargo-test test-scripts
test: cargo-test test-scripts

cargo-test:
	cargo test --locked -- --quiet

# The coverage gate, against reports made up for it, and what .gitignore
# keeps out of a commit.
test-scripts:
	node --test tests/coverage-gate.test.mjs tests/gitignore.test.mjs


# Uploads 1 MB to alt.binaries.test with the saved login and downloads it
# again. Posted articles cannot be removed.
.PHONY: test-live
test-live:
	MCYENC_LIVE=1 cargo test --locked --test live -- --ignored --nocapture


# ---------------------------------------------------------------------------
# Coverage of the tests.
#
# MCYENC_TEST_STRICT=1 turns a skipped test into a failure: a number that
# skipped 7zz and par2 would report only what needed neither.
#
# The pipeline runs coverage-run, coverage-report and coverage-gate as three
# steps, so a failing test still leaves a report and a floor check behind;
# `coverage` is the same for a laptop.

.PHONY: coverage coverage-run coverage-report coverage-gate coverage-lcov

coverage: coverage-run coverage-report coverage-gate

coverage-run:
	RUSTC_BOOTSTRAP=1 MCYENC_TEST_STRICT=1 cargo llvm-cov --branch --locked \
		--ignore-filename-regex '$(COVERAGE_IGNORE)' --json --output-path coverage.json \
		-- --quiet

# The log gets a per-directory table, the step summary the shared one
# (scripts/coverage-summary.mjs). Where GITHUB_STEP_SUMMARY is unset this
# only prints.
coverage-report:
	@test -f coverage.json || { echo "_No coverage data: the test run did not finish._" \
		| tee -a "$${GITHUB_STEP_SUMMARY:-/dev/null}"; exit 0; }
	@node tools/coverage-gate.mjs coverage.json 0
	@node scripts/coverage-summary.mjs coverage.json >> "$${GITHUB_STEP_SUMMARY:-/dev/null}"

coverage-gate:
	@node tools/coverage-gate.mjs coverage.json 100 >/dev/null

# The same run as lcov, for Coveralls.
coverage-lcov:
	RUSTC_BOOTSTRAP=1 cargo llvm-cov report --branch \
		--ignore-filename-regex '$(COVERAGE_IGNORE)' --lcov --output-path lcov.info
