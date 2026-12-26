// example.cpp — Live verification suite for the C++20 header-only Bloodgres connector.
//
// Exercises:
//   1. Database::in_memory() + ABI version check
//   2. ACID transactions (COMMIT, ROLLBACK, and RAII Transaction auto-rollback)
//   3. Exact NUMERIC(18, 4) arithmetic without floating-point drift
//   4. CHECK constraint violation throwing bloodgres::Error with sqlstate() == "23514"
//   5. COW snapshot() + branch(snap) isolation
//   6. dump_image() + Database::from_image(bytes) round-trip + corrupt image rejection
//   7. Database::open(path) + checkpoint() + durable reopen persistence

#include "bloodgres.hpp"

#include <cassert>
#include <chrono>
#include <filesystem>
#include <iostream>
#include <string>

int main() {
    assert(bloodgres::Database::abi_version() == 1u);

    // 1. Open in-memory database
    auto db = bloodgres::Database::in_memory();
    db.exec(R"SQL(
        CREATE TABLE accounts (
            id BIGSERIAL PRIMARY KEY,
            owner TEXT NOT NULL UNIQUE,
            balance NUMERIC(18, 4) NOT NULL CHECK (balance >= 0)
        );
    )SQL");

    // 2. ACID transactions + exact NUMERIC(18, 4) arithmetic
    {
        bloodgres::Transaction tx(db);
        db.exec(R"SQL(
            INSERT INTO accounts (owner, balance) VALUES
                ('alice', 1000.1250),
                ('bob',    250.8750);
        )SQL");
        tx.commit();
    }

    // Scoped RAII rollback (no commit() call)
    {
        bloodgres::Transaction tx(db);
        db.exec("UPDATE accounts SET balance = balance - 500.0000 WHERE owner = 'alice'");
        auto mid = db.query("SELECT balance FROM accounts WHERE owner = 'alice'");
        assert(mid[0].get<std::string>(0) == "500.1250");
        // Scope exits without commit -> automatic ROLLBACK!
    }

    auto sum_res = db.query(
        "SELECT sum(balance), count(*) FROM accounts"
    );
    assert(sum_res.size() == 1u);
    assert(sum_res[0].get<std::string>(0) == "1251.0000");
    assert(sum_res[0].get<int64_t>(1) == 2);

    // 3. CHECK constraint violation -> SQLSTATE 23514
    bool caught_check = false;
    try {
        db.exec("UPDATE accounts SET balance = -0.0001 WHERE owner = 'bob'");
    } catch (const bloodgres::Error& e) {
        caught_check = true;
        assert(e.sqlstate() == "23514");
    }
    assert(caught_check);

    // 4. COW snapshot() + branch(snap) isolation
    auto snap = db.snapshot();
    auto branch = db.branch(snap);

    branch.exec("INSERT INTO accounts (owner, balance) VALUES ('charlie', 42.5000)");
    db.exec("INSERT INTO accounts (owner, balance) VALUES ('dave', 10.0000)");

    assert(branch.query("SELECT count(*) FROM accounts WHERE owner = 'dave'")[0].get<int64_t>(0) == 0);
    assert(db.query("SELECT count(*) FROM accounts WHERE owner = 'charlie'")[0].get<int64_t>(0) == 0);
    assert(branch.query("SELECT sum(balance) FROM accounts")[0].get<std::string>(0) == "1293.5000");

    // 5. dump_image() + Database::from_image() round-trip + CRC32C check
    auto image = branch.dump_image();
    assert(image.size() >= 8u);
    assert(std::string_view(reinterpret_cast<const char*>(image.data()), 8u) == "BGDB0001");

    auto hydrated = bloodgres::Database::from_image(image);
    auto hres = hydrated.query("SELECT owner, balance FROM accounts WHERE owner = 'charlie'");
    assert(hres.size() == 1u);
    assert(hres[0].get<std::string>("owner") == "charlie");
    assert(hres[0].get<std::string>("balance") == "42.5000");

    // Corrupt a byte in the image -> must throw bloodgres::Error
    image[image.size() / 2u] ^= 0xFFu;
    bool caught_corrupt = false;
    try {
        (void)bloodgres::Database::from_image(image);
    } catch (const bloodgres::Error&) {
        caught_corrupt = true;
    }
    assert(caught_corrupt);

    // 6. Durable Database::open(path) + checkpoint() + reopen
    const auto stamp = std::chrono::steady_clock::now().time_since_epoch().count();
    const auto tmp_dir = std::filesystem::temp_directory_path() / ("bloodgres-cpp20-" + std::to_string(stamp));
    std::filesystem::remove_all(tmp_dir);
    {
        auto durable = bloodgres::Database::open(tmp_dir);
        durable.exec("CREATE TABLE meta (k TEXT PRIMARY KEY, v NUMERIC(10, 2) NOT NULL)");
        durable.exec("INSERT INTO meta VALUES ('pi', 3.14)");
        durable.checkpoint();
    }
    {
        auto reopened = bloodgres::Database::open(tmp_dir);
        auto r = reopened.query("SELECT v FROM meta WHERE k = 'pi'");
        assert(r.size() == 1u);
        assert(r[0].get<std::string>(0) == "3.14");
    }
    std::filesystem::remove_all(tmp_dir);

    std::cout << "C++20 Bloodgres connector live verification PASSED (6/6 checks)\n";
    return 0;
}
