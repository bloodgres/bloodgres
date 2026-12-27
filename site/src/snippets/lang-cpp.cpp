#include "bloodgres.hpp" // header-only C++20 wrapper over the in-process C ABI

int main() {
    auto db = bloodgres::Database::in_memory();
    db.exec("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT)");

    {
        bloodgres::Transaction tx(db); // rolls back unless commit() is called
        db.exec("INSERT INTO kv VALUES ('greeting', 'hello')");
        tx.commit();
    }

    auto rows = db.query("SELECT v FROM kv WHERE k = 'greeting'");
    auto value = rows[0].get<std::string>(0);

    auto snap = db.snapshot();
    auto branch = db.branch(snap); // an isolated copy in under a millisecond
}
