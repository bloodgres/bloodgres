// bloodgres.hpp — Official C++20 header-only RAII connector for Bloodgres.
//
// Wraps the native Bloodgres C ABI (`bloodgres.h` + `libbloodgres.a`) with:
//   - Automatic `thread_local` RAII `bloodgres_thread_enter()` / `bloodgres_thread_leave()`
//   - Move-only RAII `bloodgres::Database` and `bloodgres::Session` handles
//   - `Database::in_memory()`, `Database::open(path)`, `Database::from_image(bytes)`
//   - COW `snapshot()` / `branch(snap)`, `dump_image()`, `checkpoint()`, `cancel_query()`
//   - Typed `bloodgres::Error` carrying PostgreSQL `sqlstate()`, `severity()`, `routine()`
//   - RAII `bloodgres::Transaction` guard (auto-rollback on scope exit unless committed)
//
// License: MIT

#pragma once

#include "bloodgres.h"

#include <atomic>
#include <charconv>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <limits>
#include <memory>
#include <optional>
#include <span>
#include <stdexcept>
#include <string>
#include <string_view>
#include <thread>
#include <type_traits>
#include <utility>
#include <vector>

namespace bloodgres {

inline constexpr std::size_t kMaxResponseBytes = 64u * 1024u * 1024u;
inline constexpr std::size_t kMaxImageBytes = 256u * 1024u * 1024u;
inline constexpr std::size_t kMaxStartupBytes = 64u * 1024u;
inline constexpr std::size_t kInitialRxBytes = 4096u;
inline constexpr std::size_t kInitialImageBytes = 64u * 1024u;

/// Typed Bloodgres exception carrying PostgreSQL SQLSTATE, severity, routine, and ABI info.
class Error final : public std::runtime_error {
public:
    Error(
        std::string message,
        std::string sqlstate = {},
        std::string severity = {},
        std::string routine = {},
        int32_t abi_code = BLOODGRES_OK,
        bool is_trap = false
    )
        : std::runtime_error(format_what(message, sqlstate)),
          message_(std::move(message)),
          sqlstate_(std::move(sqlstate)),
          severity_(std::move(severity)),
          routine_(std::move(routine)),
          abi_code_(abi_code),
          is_trap_(is_trap) {}

    [[nodiscard]] std::string_view message() const noexcept { return message_; }
    [[nodiscard]] std::string_view sqlstate() const noexcept { return sqlstate_; }
    [[nodiscard]] std::string_view severity() const noexcept { return severity_; }
    [[nodiscard]] std::string_view routine() const noexcept { return routine_; }
    [[nodiscard]] int32_t abi_code() const noexcept { return abi_code_; }
    [[nodiscard]] bool is_trap() const noexcept { return is_trap_; }

private:
    static std::string format_what(const std::string& msg, const std::string& code) {
        if (code.empty()) {
            return msg;
        }
        return "[" + code + "] " + msg;
    }

    std::string message_;
    std::string sqlstate_;
    std::string severity_;
    std::string routine_;
    int32_t abi_code_;
    bool is_trap_;
};

/// Immutable O(1) Copy-on-Write database snapshot handle.
struct Snapshot {
    uint64_t id = 0;
};

/// Result column metadata.
struct Column {
    std::string name;
    uint32_t type_oid = 0;
};

namespace detail {

struct ThreadGuard {
    bool registered = false;

    void ensure() {
        if (!registered) {
            // `bloodgres_thread_enter()` returns 0 on success.
            if (const int32_t rc = ::bloodgres_thread_enter(); rc != 0) {
                throw Error(
                    "bloodgres_thread_enter failed with code " + std::to_string(rc),
                    "XX000", "FATAL", {}, rc, false
                );
            }
            registered = true;
        }
    }

    ~ThreadGuard() {
        if (registered) {
            ::bloodgres_thread_leave();
            registered = false;
        }
    }
};

inline void ensure_thread() {
    thread_local ThreadGuard guard;
    guard.ensure();
}

[[noreturn]] inline void throw_thread_trap() {
    const int32_t code = ::bloodgres_last_trap_code();
    const char* raw = ::bloodgres_last_trap_msg();
    std::string msg = "Blood runtime trap (code " + std::to_string(code) + "): " +
                      (raw ? std::string(raw) : std::string("unknown Blood trap"));
    throw Error(std::move(msg), "XX000", "FATAL", {}, BLOODGRES_TRAP, true);
}

inline uint16_t read_u16_be(const uint8_t* p) noexcept {
    return static_cast<uint16_t>((static_cast<uint16_t>(p[0]) << 8) | static_cast<uint16_t>(p[1]));
}

inline uint32_t read_u32_be(const uint8_t* p) noexcept {
    return (static_cast<uint32_t>(p[0]) << 24) |
           (static_cast<uint32_t>(p[1]) << 16) |
           (static_cast<uint32_t>(p[2]) << 8) |
           static_cast<uint32_t>(p[3]);
}

inline int32_t read_i32_be(const uint8_t* p) noexcept {
    const uint32_t u = read_u32_be(p);
    int32_t v = 0;
    std::memcpy(&v, &u, sizeof(v));
    return v;
}

inline void append_u32_be(std::vector<uint8_t>& out, uint32_t v) {
    out.push_back(static_cast<uint8_t>((v >> 24) & 0xFFu));
    out.push_back(static_cast<uint8_t>((v >> 16) & 0xFFu));
    out.push_back(static_cast<uint8_t>((v >> 8) & 0xFFu));
    out.push_back(static_cast<uint8_t>(v & 0xFFu));
}

inline void append_cstr(std::vector<uint8_t>& out, std::string_view s) {
    if (s.find('\0') != std::string_view::npos) {
        throw Error("PostgreSQL wire string must not contain NUL bytes", "22021");
    }
    out.insert(out.end(), s.begin(), s.end());
    out.push_back(0u);
}

struct EngineHandle {
    uint64_t handle = 0;
    std::atomic<bool> poisoned{false};

    explicit EngineHandle(uint64_t h) noexcept : handle(h) {}
    EngineHandle(const EngineHandle&) = delete;
    EngineHandle& operator=(const EngineHandle&) = delete;

    ~EngineHandle() {
        if (handle != 0 && !poisoned.load(std::memory_order_acquire)) {
            try {
                ensure_thread();
                (void)::bloodgres_engine_close(handle);
            } catch (...) {
            }
        }
    }

    void check_not_poisoned() const {
        if (poisoned.load(std::memory_order_acquire)) {
            throw Error("Bloodgres engine is poisoned after a Blood runtime trap", "XX000", "FATAL", {}, BLOODGRES_TRAP, true);
        }
    }
};

enum class FrameState { Incomplete, Ready, Malformed };

/// `copy_in` tells whether the server waits for the data of a COPY FROM STDIN.
inline FrameState scan_frames(std::span<const uint8_t> bytes, bool& copy_in) noexcept {
    std::size_t pos = 0;
    bool saw_ready = false;
    copy_in = false;
    while (pos < bytes.size()) {
        if (bytes.size() - pos < 5u) {
            return FrameState::Incomplete;
        }
        const uint8_t tag = bytes[pos];
        const uint32_t msg_len = read_u32_be(bytes.data() + pos + 1u);
        if (msg_len < 4u || static_cast<std::size_t>(msg_len) > kMaxResponseBytes) {
            return FrameState::Malformed;
        }
        if (static_cast<std::size_t>(msg_len) > bytes.size() - pos - 1u) {
            return FrameState::Incomplete;
        }
        if (tag == static_cast<uint8_t>('Z')) {
            if (msg_len != 5u) {
                return FrameState::Malformed;
            }
            saw_ready = true;
        }
        if (tag == static_cast<uint8_t>('G')) { // CopyInResponse
            copy_in = true;
        } else if (tag == static_cast<uint8_t>('E') || tag == static_cast<uint8_t>('C') ||
                   tag == static_cast<uint8_t>('Z')) {
            copy_in = false;
        }
        pos += 1u + static_cast<std::size_t>(msg_len);
    }
    return saw_ready ? FrameState::Ready : FrameState::Incomplete;
}

template <typename T>
inline constexpr bool is_supported_int_v =
    std::is_same_v<T, signed char> || std::is_same_v<T, unsigned char> ||
    std::is_same_v<T, short> || std::is_same_v<T, unsigned short> ||
    std::is_same_v<T, int> || std::is_same_v<T, unsigned int> ||
    std::is_same_v<T, long> || std::is_same_v<T, unsigned long> ||
    std::is_same_v<T, long long> || std::is_same_v<T, unsigned long long>;

template <typename T>
inline T parse_value(std::string_view text) {
    if constexpr (std::is_same_v<T, std::string>) {
        return std::string(text);
    } else if constexpr (std::is_same_v<T, std::string_view>) {
        return text;
    } else if constexpr (std::is_same_v<T, bool>) {
        if (text == "t" || text == "true" || text == "1" || text == "on" || text == "yes") {
            return true;
        }
        if (text == "f" || text == "false" || text == "0" || text == "off" || text == "no") {
            return false;
        }
        throw Error("cannot parse boolean value: '" + std::string(text) + "'", "22P02");
    } else if constexpr (is_supported_int_v<T>) {
        T val{};
        const char* begin = text.data();
        const char* end = text.data() + text.size();
        const auto [ptr, ec] = std::from_chars(begin, end, val);
        if (ec != std::errc{} || ptr != end) {
            throw Error("cannot parse integer value: '" + std::string(text) + "'", "22P02");
        }
        return val;
    } else if constexpr (std::is_floating_point_v<T>) {
        T val{};
        const char* begin = text.data();
        const char* end = text.data() + text.size();
        const auto [ptr, ec] = std::from_chars(begin, end, val);
        if (ec != std::errc{} || ptr != end) {
            throw Error("cannot parse floating-point value: '" + std::string(text) + "'", "22P02");
        }
        return val;
    } else {
        static_assert(!sizeof(T), "unsupported target type for Row::get<T>()");
    }
}

} // namespace detail

/// A single row returned by a query, holding text-encoded column values (`std::nullopt` for NULL).
class Row {
public:
    Row(std::vector<std::optional<std::string>> values, std::shared_ptr<const std::vector<Column>> cols) noexcept
        : values_(std::move(values)), cols_(std::move(cols)) {}

    [[nodiscard]] std::size_t size() const noexcept { return values_.size(); }
    [[nodiscard]] bool empty() const noexcept { return values_.empty(); }

    [[nodiscard]] bool is_null(std::size_t index) const { return !at(index).has_value(); }
    [[nodiscard]] bool is_null(std::string_view col) const { return !at(col).has_value(); }

    [[nodiscard]] const std::optional<std::string>& operator[](std::size_t index) const {
        return at(index);
    }

    [[nodiscard]] const std::optional<std::string>& at(std::size_t index) const {
        if (index >= values_.size()) {
            throw std::out_of_range("Bloodgres row column index out of range");
        }
        return values_[index];
    }

    [[nodiscard]] const std::optional<std::string>& at(std::string_view col) const {
        return at(find_column(col));
    }

    template <typename T>
    [[nodiscard]] T get(std::size_t index) const {
        const auto& cell = at(index);
        if constexpr (is_optional_v<T>) {
            if (!cell.has_value()) {
                return std::nullopt;
            }
            return detail::parse_value<typename T::value_type>(*cell);
        } else {
            if (!cell.has_value()) {
                throw Error("attempted to read SQL NULL into non-optional C++ type", "22004");
            }
            return detail::parse_value<T>(*cell);
        }
    }

    template <typename T>
    [[nodiscard]] T get(std::string_view col) const {
        return get<T>(find_column(col));
    }

private:
    template <typename U>
    struct is_optional : std::false_type {};
    template <typename U>
    struct is_optional<std::optional<U>> : std::true_type {};
    template <typename U>
    static constexpr bool is_optional_v = is_optional<U>::value;

    [[nodiscard]] std::size_t find_column(std::string_view name) const {
        if (cols_) {
            for (std::size_t i = 0; i < cols_->size(); ++i) {
                if ((*cols_)[i].name == name) {
                    return i;
                }
            }
        }
        throw std::out_of_range("Bloodgres column not found: " + std::string(name));
    }

    std::vector<std::optional<std::string>> values_;
    std::shared_ptr<const std::vector<Column>> cols_;
};

/// Result set produced by `Database::query` / `Session::query`.
class Result {
public:
    Result() : cols_(std::make_shared<std::vector<Column>>()) {}

    [[nodiscard]] const std::vector<Column>& columns() const noexcept { return *cols_; }
    [[nodiscard]] const std::vector<Row>& rows() const noexcept { return rows_; }
    [[nodiscard]] std::size_t size() const noexcept { return rows_.size(); }
    [[nodiscard]] bool empty() const noexcept { return rows_.empty(); }
    [[nodiscard]] const Row& operator[](std::size_t index) const { return rows_.at(index); }
    [[nodiscard]] std::string_view command_tag() const noexcept { return command_tag_; }
    [[nodiscard]] char tx_status() const noexcept { return tx_status_; }

    [[nodiscard]] auto begin() const noexcept { return rows_.begin(); }
    [[nodiscard]] auto end() const noexcept { return rows_.end(); }

    [[nodiscard]] std::optional<uint64_t> affected_rows() const noexcept {
        if (command_tag_.empty()) {
            return std::nullopt;
        }
        const auto sp = command_tag_.rfind(' ');
        if (sp == std::string::npos || sp + 1u >= command_tag_.size()) {
            return std::nullopt;
        }
        uint64_t n = 0;
        const char* first = command_tag_.data() + sp + 1u;
        const char* last = command_tag_.data() + command_tag_.size();
        const auto [ptr, ec] = std::from_chars(first, last, n);
        if (ec == std::errc{} && ptr == last) {
            return n;
        }
        return std::nullopt;
    }

private:
    friend class Session;

    std::shared_ptr<std::vector<Column>> cols_;
    std::vector<Row> rows_;
    std::string command_tag_;
    char tx_status_ = 0;
};

/// Move-only PostgreSQL v3.0 session bound to an in-process Bloodgres engine.
class Session {
public:
    Session(const Session&) = delete;
    Session& operator=(const Session&) = delete;

    Session(Session&& other) noexcept
        : engine_(std::move(other.engine_)),
          handle_(std::exchange(other.handle_, 0)),
          backend_pid_(std::exchange(other.backend_pid_, 0)),
          backend_secret_(std::exchange(other.backend_secret_, 0)),
          tx_status_(std::exchange(other.tx_status_, 0)),
          rx_(std::move(other.rx_)) {}

    Session& operator=(Session&& other) noexcept {
        if (this != &other) {
            close_quiet();
            engine_ = std::move(other.engine_);
            handle_ = std::exchange(other.handle_, 0);
            backend_pid_ = std::exchange(other.backend_pid_, 0);
            backend_secret_ = std::exchange(other.backend_secret_, 0);
            tx_status_ = std::exchange(other.tx_status_, 0);
            rx_ = std::move(other.rx_);
        }
        return *this;
    }

    ~Session() { close_quiet(); }

    [[nodiscard]] int32_t backend_pid() const noexcept { return backend_pid_; }
    [[nodiscard]] int32_t backend_secret() const noexcept { return backend_secret_; }
    [[nodiscard]] char tx_status() const noexcept { return tx_status_; }

    /// Execute SQL via the PostgreSQL v3.0 Simple Query protocol and return its result set.
    /// Throws `bloodgres::Error` carrying `sqlstate()` on any SQL or runtime error.
    [[nodiscard]] Result query(std::string_view sql) {
        if (sql.size() > kMaxResponseBytes - 6u) {
            throw Error("SQL query exceeds 64 MiB limit", "54000");
        }
        std::vector<uint8_t> frame;
        frame.reserve(sql.size() + 6u);
        frame.push_back(static_cast<uint8_t>('Q'));
        detail::append_u32_be(frame, static_cast<uint32_t>(4u + sql.size() + 1u));
        detail::append_cstr(frame, sql);
        return exchange(frame);
    }

    /// Execute SQL and discard rows, throwing `bloodgres::Error` on failure.
    void exec(std::string_view sql) { (void)query(sql); }

private:
    friend class Database;

    Session(
        std::shared_ptr<detail::EngineHandle> engine,
        std::string_view user,
        std::string_view database
    )
        : engine_(std::move(engine)), rx_(kInitialRxBytes) {
        if (user.empty() || database.empty()) {
            throw Error("user and database names must be non-empty", "22023");
        }
        if (user.size() > 32000u || database.size() > 32000u) {
            throw Error("PostgreSQL StartupMessage exceeds 64 KiB limit", "54000");
        }

        engine_->check_not_poisoned();
        detail::ensure_thread();

        // Build PostgreSQL v3.0 StartupMessage before opening a session so validation fails cleanly.
        std::vector<uint8_t> startup;
        startup.reserve(40u + user.size() + database.size());
        detail::append_u32_be(startup, 0u);
        detail::append_u32_be(startup, 196608u);
        detail::append_cstr(startup, "user");
        detail::append_cstr(startup, user);
        detail::append_cstr(startup, "database");
        detail::append_cstr(startup, database);
        startup.push_back(0u);
        if (startup.size() > kMaxStartupBytes) {
            throw Error("PostgreSQL StartupMessage exceeds 64 KiB limit", "54000");
        }
        const uint32_t len = static_cast<uint32_t>(startup.size());
        startup[0] = static_cast<uint8_t>((len >> 24) & 0xFFu);
        startup[1] = static_cast<uint8_t>((len >> 16) & 0xFFu);
        startup[2] = static_cast<uint8_t>((len >> 8) & 0xFFu);
        startup[3] = static_cast<uint8_t>(len & 0xFFu);

        uint64_t sess = 0;
        const int32_t st = ::bloodgres_session_open(engine_->handle, &sess);
        if (st == BLOODGRES_TRAP) {
            engine_->poisoned.store(true, std::memory_order_release);
            detail::throw_thread_trap();
        }
        if (st != BLOODGRES_OK || sess == 0) {
            throw Error("bloodgres_session_open failed", "08006", "FATAL", {}, st, false);
        }
        handle_ = sess;

        try {
            (void)exchange(startup);
        } catch (...) {
            close_quiet();
            throw;
        }
    }

    void close_quiet() noexcept {
        if (handle_ != 0 && engine_ && !engine_->poisoned.load(std::memory_order_acquire)) {
            try {
                detail::ensure_thread();
                const int32_t st = ::bloodgres_session_close(handle_);
                if (st == BLOODGRES_TRAP) {
                    engine_->poisoned.store(true, std::memory_order_release);
                }
            } catch (...) {
            }
        }
        handle_ = 0;
    }

    /// Send `input` and read the reply up to ReadyForQuery. COPY FROM STDIN is ended with CopyFail,
    /// as there is no way to give it data: it fails with SQLSTATE 57014 and the session stays usable.
    Result exchange(std::span<const uint8_t> input) {
        if (!engine_ || handle_ == 0) {
            throw Error("Bloodgres session is closed", "08003");
        }
        engine_->check_not_poisoned();
        detail::ensure_thread();

        if (rx_.size() < kInitialRxBytes) {
            rx_.resize(kInitialRxBytes);
        }

        static constexpr uint8_t kEmpty = 0;
        const uint8_t* cur_in = input.empty() ? &kEmpty : input.data();
        std::size_t cur_len = input.size();
        std::vector<uint8_t> acc;
        std::vector<uint8_t> copy_fail;

        for (;;) {
            uint64_t needed = 0;
            int32_t st = ::bloodgres_session_feed(
                handle_, cur_in, cur_len, rx_.data(), rx_.size(), &needed
            );

            for (unsigned grow_attempt = 0; st == BLOODGRES_BUF_SMALL && grow_attempt < 4u; ++grow_attempt) {
                if (needed == 0 || needed > kMaxResponseBytes) {
                    throw Error("response exceeds 64 MiB limit", "54000", "ERROR", {}, st, false);
                }
                rx_.resize(static_cast<std::size_t>(needed));
                needed = 0;
                cur_in = &kEmpty;
                cur_len = 0;
                st = ::bloodgres_session_feed(
                    handle_, cur_in, cur_len, rx_.data(), rx_.size(), &needed
                );
            }

            if (st == BLOODGRES_TRAP) {
                engine_->poisoned.store(true, std::memory_order_release);
                detail::throw_thread_trap();
            }
            if (st == BLOODGRES_WOULD_BLOCK) {
                cur_in = &kEmpty;
                cur_len = 0;
                std::this_thread::sleep_for(std::chrono::milliseconds(1));
                continue;
            }
            if (st == BLOODGRES_TERMINATED) {
                throw Error("session terminated unexpectedly", "08006", "FATAL", {}, st, false);
            }
            // NEED_MORE comes with output as well, which tells whether it is for a COPY.
            if (st != BLOODGRES_OK && st != BLOODGRES_NEED_MORE) {
                throw Error("bloodgres_session_feed failed", "XX000", "ERROR", {}, st, false);
            }
            if (needed > rx_.size()) {
                throw Error("engine reported more bytes than buffer capacity", "08P01");
            }

            const std::size_t written = static_cast<std::size_t>(needed);
            cur_in = &kEmpty;
            cur_len = 0;
            if (written == 0 && st == BLOODGRES_OK) {
                throw Error("empty response before ReadyForQuery", "08P01");
            }
            if (written > kMaxResponseBytes - acc.size()) {
                throw Error("accumulated response exceeds 64 MiB limit", "54000");
            }
            acc.insert(acc.end(), rx_.data(), rx_.data() + written);

            bool copy_in = false;
            const auto fstate = detail::scan_frames(acc, copy_in);
            if (fstate == detail::FrameState::Ready) {
                break;
            }
            if (fstate == detail::FrameState::Malformed) {
                throw Error("malformed PostgreSQL backend frame", "08P01");
            }
            if (copy_in && copy_fail.empty()) {
                constexpr std::string_view reason = "COPY FROM STDIN is not supported by this connector";
                copy_fail.assign({static_cast<uint8_t>('f'), 0, 0, 0, static_cast<uint8_t>(4u + reason.size() + 1u)});
                copy_fail.insert(copy_fail.end(), reason.begin(), reason.end());
                copy_fail.push_back(0);
                cur_in = copy_fail.data();
                cur_len = copy_fail.size();
                continue;
            }
            if (st == BLOODGRES_NEED_MORE) {
                throw Error("incomplete PostgreSQL message", "08P01", "ERROR", {}, st, false);
            }
        }

        if (rx_.size() > 64u * 1024u) {
            rx_.resize(kInitialRxBytes);
            rx_.shrink_to_fit();
        }

        return parse_response(acc);
    }

    Result parse_response(std::span<const uint8_t> bytes) {
        Result res;
        std::optional<Error> sql_err;
        std::size_t pos = 0;

        while (pos + 5u <= bytes.size()) {
            const uint8_t tag = bytes[pos];
            const uint32_t msg_len = detail::read_u32_be(bytes.data() + pos + 1u);
            if (msg_len < 4u || static_cast<std::size_t>(msg_len) > bytes.size() - pos - 1u) {
                throw Error("malformed PostgreSQL backend frame", "08P01");
            }
            const uint8_t* body = bytes.data() + pos + 5u;
            const std::size_t body_len = static_cast<std::size_t>(msg_len) - 4u;

            switch (tag) {
                case 'K': // BackendKeyData
                    if (body_len >= 8u) {
                        backend_pid_ = detail::read_i32_be(body);
                        backend_secret_ = detail::read_i32_be(body + 4u);
                    }
                    break;
                case 'T': { // RowDescription
                    if (body_len < 2u) {
                        throw Error("truncated RowDescription", "08P01");
                    }
                    res.cols_ = std::make_shared<std::vector<Column>>();
                    res.rows_.clear();
                    const uint16_t ncols = detail::read_u16_be(body);
                    res.cols_->reserve(ncols);
                    std::size_t p = 2u;
                    for (uint16_t i = 0; i < ncols; ++i) {
                        const void* nul = std::memchr(body + p, 0, body_len - p);
                        if (!nul) {
                            throw Error("unterminated column name", "08P01");
                        }
                        const std::size_t nlen =
                            static_cast<std::size_t>(static_cast<const uint8_t*>(nul) - (body + p));
                        std::string name(reinterpret_cast<const char*>(body + p), nlen);
                        p += nlen + 1u;
                        if (body_len - p < 18u) {
                            throw Error("truncated column descriptor", "08P01");
                        }
                        const uint32_t oid = detail::read_u32_be(body + p + 6u);
                        p += 18u;
                        res.cols_->push_back(Column{std::move(name), oid});
                    }
                    break;
                }
                case 'D': { // DataRow
                    if (body_len < 2u) {
                        throw Error("truncated DataRow", "08P01");
                    }
                    const uint16_t nvals = detail::read_u16_be(body);
                    std::vector<std::optional<std::string>> cells;
                    cells.reserve(nvals);
                    std::size_t p = 2u;
                    for (uint16_t i = 0; i < nvals; ++i) {
                        if (body_len - p < 4u) {
                            throw Error("truncated DataRow field length", "08P01");
                        }
                        const int32_t vlen = detail::read_i32_be(body + p);
                        p += 4u;
                        if (vlen == -1) {
                            cells.emplace_back(std::nullopt);
                        } else if (vlen < -1) {
                            throw Error("invalid negative DataRow field length", "08P01");
                        } else {
                            const std::size_t ulen = static_cast<std::size_t>(vlen);
                            if (body_len - p < ulen) {
                                throw Error("truncated DataRow field value", "08P01");
                            }
                            cells.emplace_back(std::in_place, reinterpret_cast<const char*>(body + p), ulen);
                            p += ulen;
                        }
                    }
                    res.rows_.emplace_back(std::move(cells), res.cols_);
                    break;
                }
                case 'C': // CommandComplete
                    if (body_len > 0) {
                        std::size_t tlen = body_len;
                        if (body[tlen - 1u] == 0) {
                            --tlen;
                        }
                        res.command_tag_.assign(reinterpret_cast<const char*>(body), tlen);
                    }
                    break;
                case 'E': { // ErrorResponse
                    std::string code = "XX000";
                    std::string msg = "unknown PostgreSQL error";
                    std::string sev = "ERROR";
                    std::string routine;
                    bool has_v = false;
                    std::size_t p = 0;
                    while (p < body_len && body[p] != 0) {
                        const uint8_t kind = body[p++];
                        const void* nul = std::memchr(body + p, 0, body_len - p);
                        if (!nul) {
                            break;
                        }
                        const std::size_t flen =
                            static_cast<std::size_t>(static_cast<const uint8_t*>(nul) - (body + p));
                        std::string_view val(reinterpret_cast<const char*>(body + p), flen);
                        if (kind == 'C') {
                            code.assign(val);
                        } else if (kind == 'M') {
                            msg.assign(val);
                        } else if (kind == 'V') {
                            sev.assign(val);
                            has_v = true;
                        } else if (kind == 'S' && !has_v) {
                            sev.assign(val);
                        } else if (kind == 'R') {
                            routine.assign(val);
                        }
                        p += flen + 1u;
                    }
                    sql_err.emplace(std::move(msg), std::move(code), std::move(sev), std::move(routine));
                    break;
                }
                case 'Z': // ReadyForQuery
                    if (body_len >= 1u) {
                        tx_status_ = static_cast<char>(body[0]);
                        res.tx_status_ = tx_status_;
                    }
                    break;
                default:
                    break;
            }
            pos += 1u + static_cast<std::size_t>(msg_len);
        }

        if (sql_err.has_value()) {
            throw std::move(*sql_err);
        }
        return res;
    }

    std::shared_ptr<detail::EngineHandle> engine_;
    uint64_t handle_ = 0;
    int32_t backend_pid_ = 0;
    int32_t backend_secret_ = 0;
    char tx_status_ = 0;
    std::vector<uint8_t> rx_;
};

/// Move-only RAII embedded Bloodgres database handle with a built-in default session.
class Database {
public:
    Database(const Database&) = delete;
    Database& operator=(const Database&) = delete;
    Database(Database&&) noexcept = default;
    Database& operator=(Database&&) noexcept = default;
    ~Database() = default;

    /// Open a sub-millisecond in-memory Bloodgres database.
    [[nodiscard]] static Database in_memory(
        std::string_view user = "postgres",
        std::string_view database = "postgres"
    ) {
        return open_raw(":memory:", user, database);
    }

    /// Open or create a durable Bloodgres database directory (refuses symlink destinations).
    [[nodiscard]] static Database open(
        const std::filesystem::path& path,
        std::string_view user = "postgres",
        std::string_view database = "postgres"
    ) {
        if (path.empty()) {
            throw Error("database directory path must not be empty", "22023");
        }
        if (path == ":memory:") {
            return in_memory(user, database);
        }
        auto normalized = path.lexically_normal();
        // Strip trailing slash/dot so symlink_status inspects the directory entry itself.
        while (normalized.filename().empty() || normalized.filename() == ".") {
            auto parent = normalized.parent_path();
            if (parent.empty() || parent == normalized) {
                break;
            }
            normalized = std::move(parent);
        }
        const auto status = std::filesystem::symlink_status(normalized);
        if (std::filesystem::is_symlink(status)) {
            throw Error("database directory must not be a symlink", "22023");
        }
        if (!std::filesystem::exists(status)) {
            std::filesystem::create_directories(normalized);
            std::filesystem::permissions(
                normalized,
                std::filesystem::perms::owner_all,
                std::filesystem::perm_options::replace
            );
        }
        const auto u8 = normalized.u8string();
        std::string utf8_path(reinterpret_cast<const char*>(u8.data()), u8.size());
        return open_raw(utf8_path, user, database);
    }

    /// Open a fresh in-memory database hydrated from a CRC32C-verified snapshot image.
    [[nodiscard]] static Database from_image(
        std::span<const uint8_t> bytes,
        std::string_view user = "postgres",
        std::string_view database = "postgres"
    ) {
        if (bytes.empty()) {
            throw Error("snapshot image is empty", "22023", "ERROR", {}, BLOODGRES_ERR_INVALID, false);
        }
        detail::ensure_thread();
        uint64_t handle = 0;
        const int32_t st = ::bloodgres_engine_load_image(bytes.data(), bytes.size(), &handle);
        if (st == BLOODGRES_TRAP) {
            detail::throw_thread_trap();
        }
        if (st != BLOODGRES_OK || handle == 0) {
            throw Error("bloodgres_engine_load_image failed (invalid or corrupt image)", "22P02", "ERROR", {}, st, false);
        }
        auto eng = std::make_shared<detail::EngineHandle>(handle);
        return Database(std::move(eng), user, database);
    }

    [[nodiscard]] static uint32_t abi_version() {
        detail::ensure_thread();
        return ::bloodgres_abi_version();
    }

    /// Capture an immutable O(1) Copy-on-Write snapshot of all committed state.
    [[nodiscard]] Snapshot snapshot() const {
        ensure_open();
        engine_->check_not_poisoned();
        detail::ensure_thread();
        uint64_t id = 0;
        const int32_t st = ::bloodgres_engine_snapshot(engine_->handle, &id);
        if (st == BLOODGRES_TRAP) {
            engine_->poisoned.store(true, std::memory_order_release);
            detail::throw_thread_trap();
        }
        if (st != BLOODGRES_OK) {
            throw Error("bloodgres_engine_snapshot failed", "XX000", "ERROR", {}, st, false);
        }
        return Snapshot{id};
    }

    /// Spawn a brand-new isolated `Database` branched from `snap` in sub-millisecond time.
    [[nodiscard]] Database branch(
        Snapshot snap,
        std::string_view user = "postgres",
        std::string_view database = "postgres"
    ) const {
        ensure_open();
        engine_->check_not_poisoned();
        detail::ensure_thread();
        uint64_t child = 0;
        const int32_t st = ::bloodgres_engine_branch(engine_->handle, snap.id, &child);
        if (st == BLOODGRES_TRAP) {
            engine_->poisoned.store(true, std::memory_order_release);
            detail::throw_thread_trap();
        }
        if (st != BLOODGRES_OK || child == 0) {
            throw Error("bloodgres_engine_branch failed", "XX000", "ERROR", {}, st, false);
        }
        auto eng = std::make_shared<detail::EngineHandle>(child);
        return Database(std::move(eng), user, database);
    }

    /// Serialize a consistent CRC32C-checksummed `db.bg` image of all committed state.
    [[nodiscard]] std::vector<uint8_t> dump_image() const {
        ensure_open();
        engine_->check_not_poisoned();
        detail::ensure_thread();

        std::vector<uint8_t> buf(kInitialImageBytes);
        for (unsigned attempt = 0; attempt < 16u; ++attempt) {
            uint64_t needed = 0;
            const int32_t st = ::bloodgres_engine_dump_image(
                engine_->handle, buf.data(), buf.size(), &needed
            );
            if (st == BLOODGRES_TRAP) {
                engine_->poisoned.store(true, std::memory_order_release);
                detail::throw_thread_trap();
            }
            if (st == BLOODGRES_OK) {
                if (needed > buf.size()) {
                    throw Error("engine reported more image bytes than buffer holds", "08P01");
                }
                buf.resize(static_cast<std::size_t>(needed));
                buf.shrink_to_fit();
                return buf;
            }
            if (st == BLOODGRES_BUF_SMALL) {
                if (needed <= buf.size() || needed > kMaxImageBytes) {
                    throw Error("database image exceeds 256 MiB limit", "54000", "ERROR", {}, st, false);
                }
                std::size_t target = static_cast<std::size_t>(needed);
                if (attempt > 0) {
                    const std::size_t headroom = std::max<std::size_t>(target / 8u, 4096u);
                    target = (target <= kMaxImageBytes - headroom) ? (target + headroom) : kMaxImageBytes;
                }
                buf.resize(target);
                continue;
            }
            throw Error("bloodgres_engine_dump_image failed", "XX000", "ERROR", {}, st, false);
        }
        throw Error("database grew continuously while dumping image", "55000");
    }

    /// Flush a durable checkpoint (`db.bg` + truncated `wal.bg`). No-op on in-memory databases.
    void checkpoint() const {
        ensure_open();
        engine_->check_not_poisoned();
        detail::ensure_thread();
        const int32_t st = ::bloodgres_engine_checkpoint(engine_->handle);
        if (st == BLOODGRES_TRAP) {
            engine_->poisoned.store(true, std::memory_order_release);
            detail::throw_thread_trap();
        }
        if (st != BLOODGRES_OK) {
            throw Error("bloodgres_engine_checkpoint failed", "XX000", "ERROR", {}, st, false);
        }
    }

    /// Request cancellation of a session identified by its `BackendKeyData` `(pid, secret_key)`.
    [[nodiscard]] bool cancel_query(int32_t pid, int32_t secret_key) const {
        ensure_open();
        engine_->check_not_poisoned();
        detail::ensure_thread();
        const int32_t st = ::bloodgres_engine_cancel_query(engine_->handle, pid, secret_key);
        if (st == BLOODGRES_TRAP) {
            engine_->poisoned.store(true, std::memory_order_release);
            detail::throw_thread_trap();
        }
        if (st == BLOODGRES_OK) {
            return true;
        }
        if (st == BLOODGRES_ERR_NOT_FOUND) {
            return false;
        }
        throw Error("bloodgres_engine_cancel_query failed", "XX000", "ERROR", {}, st, false);
    }

    [[nodiscard]] uint64_t wal_bytes() const {
        ensure_open();
        engine_->check_not_poisoned();
        detail::ensure_thread();
        return ::bloodgres_engine_wal_bytes(engine_->handle);
    }

    /// Open an additional independent MVCC session against this engine.
    [[nodiscard]] Session open_session(
        std::string_view user = "postgres",
        std::string_view database = "postgres"
    ) const {
        ensure_open();
        return Session(engine_, user, database);
    }

    [[nodiscard]] Result query(std::string_view sql) {
        ensure_open();
        return session_->query(sql);
    }

    void exec(std::string_view sql) {
        ensure_open();
        session_->exec(sql);
    }

    [[nodiscard]] int32_t backend_pid() const noexcept {
        return session_ ? session_->backend_pid() : 0;
    }

    [[nodiscard]] int32_t backend_secret() const noexcept {
        return session_ ? session_->backend_secret() : 0;
    }

    [[nodiscard]] bool is_poisoned() const noexcept {
        return !engine_ || engine_->poisoned.load(std::memory_order_acquire);
    }

    /// Expose the default session for Transaction(Session&) interoperability.
    [[nodiscard]] Session& default_session() {
        ensure_open();
        return *session_;
    }

private:
    Database(
        std::shared_ptr<detail::EngineHandle> engine,
        std::string_view user,
        std::string_view database
    )
        : engine_(std::move(engine)),
          session_(new Session(engine_, user, database)) {}

    static Database open_raw(
        std::string_view path,
        std::string_view user,
        std::string_view database
    ) {
        if (path.empty() || path.find('\0') != std::string_view::npos) {
            throw Error("database path must be non-empty and contain no NUL bytes", "22023");
        }
        detail::ensure_thread();
        uint64_t handle = 0;
        const int32_t st = ::bloodgres_engine_open(
            reinterpret_cast<const uint8_t*>(path.data()), path.size(), &handle
        );
        if (st == BLOODGRES_TRAP) {
            detail::throw_thread_trap();
        }
        if (st != BLOODGRES_OK || handle == 0) {
            throw Error("bloodgres_engine_open failed for path: " + std::string(path), "08006", "FATAL", {}, st, false);
        }
        auto eng = std::make_shared<detail::EngineHandle>(handle);
        return Database(std::move(eng), user, database);
    }

    void ensure_open() const {
        if (!engine_ || !session_) {
            throw Error("Bloodgres database handle has been moved from", "08003");
        }
    }

    std::shared_ptr<detail::EngineHandle> engine_;
    std::unique_ptr<Session> session_;
};

/// Scoped RAII SQL transaction: issues `BEGIN` on construction and `ROLLBACK` on destruction
/// unless `commit()` or `rollback()` is called first. Works with both `Database` and `Session`.
class Transaction {
public:
    explicit Transaction(Database& db) : session_(&db.default_session()) {
        session_->exec("BEGIN");
    }
    explicit Transaction(Session& session) : session_(&session) {
        session_->exec("BEGIN");
    }
    Transaction(const Transaction&) = delete;
    Transaction& operator=(const Transaction&) = delete;

    void commit() {
        if (!done_) {
            // Mark done BEFORE exec so a failed deferred COMMIT (which already aborts the tx)
            // never causes ~Transaction() to roll back a subsequent transaction in the same scope.
            done_ = true;
            session_->exec("COMMIT");
        }
    }

    void rollback() {
        if (!done_) {
            done_ = true;
            session_->exec("ROLLBACK");
        }
    }

    ~Transaction() {
        if (!done_ && session_) {
            try {
                session_->exec("ROLLBACK");
            } catch (...) {
            }
        }
    }

private:
    Session* session_;
    bool done_ = false;
};

} // namespace bloodgres
