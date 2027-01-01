# Version 0.6.2: the repository, with the WebAssembly file of the release (Node 18+, bundlers, browsers).
git clone --branch v0.6.2 https://github.com/bloodgres/bloodgres
curl -L -o bloodgres/js/dist/bloodgres.oz.wasm \
  https://github.com/bloodgres/bloodgres/releases/download/v0.6.2/bloodgres.oz.wasm
npm install ./bloodgres/js

# npm and JSR still have 0.5.0:
npm install @bloodgres/bloodgres
deno add jsr:@bloodgres/bloodgres
