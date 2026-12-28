.PHONY: list all test check clippy clean docs-serve

TOOLS := prism-desk ghost-display stemwire sonar-room swarm-arena hivemind phantom kernel-warp timewarp airbeam
JOBS ?= 4

list:
	@printf '%s\n' $(TOOLS)

all:
	./install.sh all

test:
	@for t in $(TOOLS); do \
		echo "==> testing $$t"; \
		(cd tools/$$t && CARGO_BUILD_JOBS=$(JOBS) cargo test) || exit 1; \
	done

clippy:
	@for t in $(TOOLS); do \
		echo "==> clippy $$t"; \
		(cd tools/$$t && CARGO_BUILD_JOBS=$(JOBS) cargo clippy --all-targets) || exit 1; \
	done

clean:
	@for t in $(TOOLS); do \
		(cd tools/$$t && cargo clean); \
	done

docs-serve:
	python3 -m http.server 4173 --directory docs
