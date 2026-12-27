package main

import (
	"context"
	"log"

	"github.com/jackc/pgx/v5/pgxpool"
	bloodgres "github.com/luisfelipeluis49/bloodgres/connectors/go"
	"gorm.io/driver/postgres"
	"gorm.io/gorm"
)

func main() {
	ctx := context.Background()

	// DataDir makes it durable. Leave it empty for an in-memory server.
	bg, err := bloodgres.Start(ctx, bloodgres.Options{Database: "app", DataDir: "./data/bloodgres"})
	if err != nil {
		log.Fatal(err)
	}
	defer bg.Close()

	// pgx/v5: PgxDSN() is loopback TCP, UDSDSN() is the 0700 Unix socket.
	pool, err := pgxpool.New(ctx, bg.PgxDSN())
	if err != nil {
		log.Fatal(err)
	}
	defer pool.Close()

	// GORM uses the same DSN.
	db, err := gorm.Open(postgres.Open(bg.PgxDSN()), &gorm.Config{})
	if err != nil {
		log.Fatal(err)
	}
	_ = db
}
