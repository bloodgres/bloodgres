# bloodgres-sys

Raw C-ABI bindings to [Bloodgres](https://github.com/luisfelipeluis49/bloodgres), an embedded
PostgreSQL-dialect database written in Blood. Most programs want the safe `bloodgres` crate.

The crate links a native library that it does not contain and never downloads. Point
`BLOODGRES_LIB_DIR` at a directory that holds it (`libbloodgres.a` on Linux and Apple Silicon):

```sh
BLOODGRES_LIB_DIR=/absolute/path/to/lib cargo build
```

The other ways to supply it (prebuilt platform packages, the `from-source` feature) and the
platform support table are in
[docs/PACKAGING.md](https://github.com/luisfelipeluis49/bloodgres/blob/main/docs/PACKAGING.md).
