# From a checkout: build the WebAssembly module, then install the package by path.
./scripts/build-wasm.sh                  # -> js/dist/bloodgres.oz.wasm
cd ../your-app && npm install ../bloodgres/js

# Once 0.5.0 is on the registries:
npm install @bloodgres/bloodgres         # npm
deno add jsr:@bloodgres/bloodgres        # JSR
