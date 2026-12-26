/**
 * Make dist/ from src/: `mod.mjs`, `wire.mjs`, and `opfs.mjs` for Node and bundlers, and their
 * type declarations. They are committed, so that nothing has to be built to use or test the
 * package.
 *
 * With `--check`, change nothing and fail if they are out of date.
 */
import ts from "npm:typescript@5.9.2";

const root = new URL("..", import.meta.url);
const modules = ["mod", "wire", "opfs"];
const options: ts.CompilerOptions = {
  target: ts.ScriptTarget.ES2022,
  module: ts.ModuleKind.ESNext,
  isolatedModules: true,
  isolatedDeclarations: true,
  declaration: true,
};

function emit(name: string, source: string): [file: string, text: string][] {
  const js = ts.transpileModule(source, { compilerOptions: options, fileName: `${name}.ts` });
  const types = ts.transpileDeclaration(source, { compilerOptions: options, fileName: `${name}.ts` });
  const problems = types.diagnostics ?? [];
  if (problems.length > 0) throw new Error(problems.map((d) => ts.flattenDiagnosticMessageText(d.messageText, "\n")).join("\n"));
  // Types for `./wire.js` are looked up in wire.d.ts.
  const link = (text: string, extension: string) => text.replace(/(from "\.\/\w+)\.ts"/g, `$1.${extension}"`);
  // Inside dist/mod.mjs the engine sits right next to the script, not up and back down `../dist/`.
  const jsOut = link(js.outputText, "mjs").replaceAll("../dist/bloodgres.oz.wasm", "./bloodgres.oz.wasm");
  return [[`${name}.mjs`, jsOut], [`${name}.d.ts`, link(types.outputText, "js")]];
}

const check = Deno.args.includes("--check");
let stale = false;
if (!check) await Deno.mkdir(new URL("dist/", root), { recursive: true });
for (const name of modules) {
  const source = await Deno.readTextFile(new URL(`src/${name}.ts`, root));
  for (const [file, text] of emit(name, source)) {
    const target = new URL(`dist/${file}`, root);
    if (!check) {
      await Deno.writeTextFile(target, text);
    } else if (await Deno.readTextFile(target).catch(() => "") !== text) {
      console.error(`dist/${file} is out of date: run the build script`);
      stale = true;
    }
  }
}
if (stale) Deno.exit(1);
