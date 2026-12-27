use bloodgres::Server;

// In memory: for tests, previews and anything you can rebuild.
let server = Server::in_memory()?;
let url = server.url("app"); // 0700 Unix socket on Linux and macOS, loopback TCP on Windows

// On disk, one process: created on first use, recovered from its WAL on the next start.
let server = Server::open("storage/bloodgres")?;

// On disk, many processes: the first caller owns the directory and serves it;
// later callers, in this process or another, get a client handle to the same server.
let handle = bloodgres::shared("storage/bloodgres")?;
let url = handle.url("app");
