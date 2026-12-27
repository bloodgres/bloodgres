package orders_test

import (
	"context"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
	bloodgres "github.com/luisfelipeluis49/bloodgres/connectors/go"
)

func TestOrders(t *testing.T) {
	// Starts a server for this test and stops it when the test ends.
	bg := bloodgres.NewTestServer(t, bloodgres.Options{Database: "orders"})

	pool, err := pgxpool.New(context.Background(), bg.PgxDSN())
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()

	var sum int
	if err := pool.QueryRow(context.Background(), "SELECT 1 + 1").Scan(&sum); err != nil {
		t.Fatal(err)
	}
}
