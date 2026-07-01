.PHONY: build check clean fmt

clean:
	cargo clean

fmt:
	cargo +nightly fmt --all

build:
	cargo build --target wasm32-wasip1 --profile release-wasm
	wasm-strip target/wasm32-wasip1/release-wasm/continuous-intra-nav-jaaa.wasm;
	wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int target/wasm32-wasip1/release-wasm/continuous-intra-nav-jaaa.wasm -o target/wasm32-wasip1/release-wasm/continuous-intra-nav-jaaa.wasm;

install-tools:
	bun install
