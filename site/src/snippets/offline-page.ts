// main.ts: the page never blocks on the database.
const worker = new Worker(new URL("./db.worker.ts", import.meta.url), { type: "module" });

worker.onmessage = ({ data }) => {
  if (data.type === "ready") console.log(data.restored ? "welcome back" : "fresh database");
  if (data.type === "results") render(data.rows);
};

document.querySelector("#add")!.addEventListener("click", () => {
  worker.postMessage({ type: "add", body: "Works on a plane." });
});
document.querySelector("#search")!.addEventListener("input", (event) => {
  worker.postMessage({ type: "search", words: (event.target as HTMLInputElement).value });
});
