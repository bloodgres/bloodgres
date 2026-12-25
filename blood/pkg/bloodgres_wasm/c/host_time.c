#include <stdint.h>

// The wall clock of the host in Unix nanoseconds. Blood has no global variables, and a module
// without imports cannot ask for the time, so the host leaves it here (bloodgres_wasm_set_time_ns).
static _Atomic uint64_t host_time_ns;

void bloodgres_host_time_store(uint64_t ns) { host_time_ns = ns; }
uint64_t bloodgres_host_time_load(void) { return host_time_ns; }
