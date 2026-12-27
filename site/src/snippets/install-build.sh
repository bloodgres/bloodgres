git clone https://github.com/luisfelipeluis49/bloodgres.git
cd bloodgres

# 1. The engine: a static library with a C header (needs Blood 0.0.23 and Clang 16+).
./scripts/build-native.sh                # -> blood/target/libbloodgres.a

# 2. The command-line server (needs Rust 1.99+).
cargo build --release --bin bloodgres    # -> target/release/bloodgres
export PATH="$PWD/target/release:$PATH"

bloodgres --version
#  bloodgres 0.1.0
