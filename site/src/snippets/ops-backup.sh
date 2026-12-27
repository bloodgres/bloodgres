# Offline: stop the server that owns the directory, then snapshot it.
bloodgres snapshot --dir ./data/bloodgres --out backup.bgimg
bloodgres verify backup.bgimg                     # CRC32C and format check
bloodgres restore --in backup.bgimg --dir ./data/restored
