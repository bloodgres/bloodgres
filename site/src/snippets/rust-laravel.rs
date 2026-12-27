// In-memory: sub-millisecond startup and copy-on-write branching for #[laravel::test]
use bloodgres::Server;
let server = Server::in_memory()?;
let url = server.url("app");

// Persistent, shared by the web server, the queue worker and the Artisan CLI
let handle = bloodgres::shared("storage/bloodgres")?;
let url = handle.url("app");
