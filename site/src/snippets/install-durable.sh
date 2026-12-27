# A durable database in a directory. Several --db flags create several databases.
bloodgres serve --dir ./data/bloodgres --db app --db analytics --ready-file /tmp/bg.env

# Offline backup, check and restore. Stop the server that owns the directory first.
bloodgres snapshot --dir ./data/bloodgres --out backup.bgimg
bloodgres verify backup.bgimg
bloodgres restore --in backup.bgimg --dir ./data/restored
