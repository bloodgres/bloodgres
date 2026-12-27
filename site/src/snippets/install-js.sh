# Install from npm or JSR (includes prebuilt zero-import bloodgres.oz.wasm):
npm install @bloodgres/bloodgres         # Node 18+, bundlers, browsers
deno add jsr:@bloodgres/bloodgres        # Deno / JSR

# Or build the WebAssembly module from a checkout:
./scripts/build-wasm.sh                  # -> js/dist/bloodgres.oz.wasm
