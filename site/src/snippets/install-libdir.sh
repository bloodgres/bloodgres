# Already built libbloodgres.a? Point Cargo at it and drop the from-source feature.
# Use an absolute path.
BLOODGRES_LIB_DIR=/absolute/path/to/bloodgres/blood/target cargo build
