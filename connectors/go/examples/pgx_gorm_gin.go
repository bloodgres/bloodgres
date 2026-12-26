//go:build ignore

// Idiomatic Go 1.22+ framework & driver recipes for Bloodgres:
//   1. pgx/v5 + pgxpool (with pgvector HNSW)
//   2. database/sql via pgx/v5/stdlib
//   3. GORM (gorm.io/driver/postgres)
//   4. sqlc repository pattern backed by pgxpool.Pool
//   5. Gin, Echo, and Fiber HTTP services + zero-Docker testing with bloodgres.NewTestServer(t)
//
// This file uses `//go:build ignore` so the parent `connectors/go` module retains
// zero non-stdlib dependencies in go.mod. Copy any function into your application module.
package main

import (
	"context"
	"database/sql"
	"fmt"
	"log"
	"net/http"

	"github.com/gin-gonic/gin"
	"github.com/gofiber/fiber/v2"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
	_ "github.com/jackc/pgx/v5/stdlib"
	"github.com/labstack/echo/v4"
	bloodgres "github.com/luisfelipeluis49/bloodgres/connectors/go"
	"gorm.io/driver/postgres"
	"gorm.io/gorm"
)

// -----------------------------------------------------------------------------
// 1. pgx/v5 + pgxpool (including native pgvector HNSW)
// -----------------------------------------------------------------------------

func examplePgxPool(ctx context.Context) error {
	bg, err := bloodgres.Start(ctx, bloodgres.Options{
		Database: "pgx_app",
	})
	if err != nil {
		return err
	}
	defer bg.Close()

	// Use bg.PgxDSN() (loopback TCP, portable) or bg.UDSDSN() (0700 Unix socket, 5-20us RTT).
	pool, err := pgxpool.New(ctx, bg.PgxDSN())
	if err != nil {
		return err
	}
	defer pool.Close()

	_, err = pool.Exec(ctx, `
		CREATE EXTENSION IF NOT EXISTS vector;
		CREATE TABLE documents (
			id BIGSERIAL PRIMARY KEY,
			title TEXT NOT NULL,
			embedding vector(4) NOT NULL
		);
		CREATE INDEX documents_emb_hnsw ON documents USING hnsw (embedding vector_cosine_ops);
	`)
	if err != nil {
		return err
	}

	_, err = pool.Exec(
		ctx,
		"INSERT INTO documents (title, embedding) VALUES ($1, $2::vector)",
		"Embedded PostgreSQL in Go",
		"[1, 0, 0, 0]",
	)
	if err != nil {
		return err
	}

	var topTitle string
	err = pool.QueryRow(
		ctx,
		"SELECT title FROM documents ORDER BY embedding <=> $1::vector LIMIT 1",
		"[0.98, 0.02, 0, 0]",
	).Scan(&topTitle)
	if err != nil {
		return err
	}
	fmt.Println("pgx top match:", topTitle)
	return nil
}

// -----------------------------------------------------------------------------
// 2. database/sql via pgx/v5/stdlib
// -----------------------------------------------------------------------------

func exampleDatabaseSQL(ctx context.Context) error {
	bg, err := bloodgres.Start(ctx, bloodgres.Options{
		DataDir:  ".bloodgres/stdlib",
		Database: "stdlib_app",
	})
	if err != nil {
		return err
	}
	defer bg.Close()

	db, err := sql.Open("pgx", bg.PgxDSN())
	if err != nil {
		return err
	}
	defer db.Close()

	if _, err := db.ExecContext(ctx, "CREATE TABLE IF NOT EXISTS health (id INT PRIMARY KEY, ok BOOLEAN)"); err != nil {
		return err
	}
	if _, err := db.ExecContext(ctx, "INSERT INTO health VALUES (1, true) ON CONFLICT (id) DO NOTHING"); err != nil {
		return err
	}

	var ok bool
	if err := db.QueryRowContext(ctx, "SELECT ok FROM health WHERE id = 1").Scan(&ok); err != nil {
		return err
	}
	fmt.Println("database/sql healthy:", ok)
	return nil
}

// -----------------------------------------------------------------------------
// 3. GORM (gorm.io/driver/postgres)
// -----------------------------------------------------------------------------

type Account struct {
	ID    uint   `gorm:"primaryKey"`
	Email string `gorm:"uniqueIndex;not null"`
	Plan  string `gorm:"default:'pro'"`
}

func exampleGORM(ctx context.Context) error {
	bg, err := bloodgres.Start(ctx, bloodgres.Options{Database: "gorm_app"})
	if err != nil {
		return err
	}
	defer bg.Close()

	db, err := gorm.Open(postgres.Open(bg.PgxDSN()), &gorm.Config{})
	if err != nil {
		return err
	}
	if err := db.AutoMigrate(&Account{}); err != nil {
		return err
	}

	return db.Transaction(func(tx *gorm.DB) error {
		return tx.Create(&Account{Email: "ada@bloodgres.dev", Plan: "enterprise"}).Error
	})
}

// -----------------------------------------------------------------------------
// 4. sqlc Repository Pattern (accepting *pgxpool.Pool or pgx.Tx via DBTX)
// -----------------------------------------------------------------------------

type DBTX interface {
	Exec(ctx context.Context, sql string, arguments ...any) (pgconn.CommandTag, error)
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
}

type UserQueries struct {
	db DBTX
}

func NewUserQueries(db DBTX) *UserQueries {
	return &UserQueries{db: db}
}

func (q *UserQueries) CountUsers(ctx context.Context) (int64, error) {
	var total int64
	err := q.db.QueryRow(ctx, "SELECT count(*) FROM users").Scan(&total)
	return total, err
}

// -----------------------------------------------------------------------------
// 5. Gin, Echo & Fiber HTTP Integrations
// -----------------------------------------------------------------------------

func newGinRouter(pool *pgxpool.Pool) *gin.Engine {
	r := gin.Default()
	r.GET("/healthz", func(c *gin.Context) {
		var one int
		if err := pool.QueryRow(c.Request.Context(), "SELECT 1").Scan(&one); err != nil {
			c.JSON(http.StatusServiceUnavailable, gin.H{"error": err.Error()})
			return
		}
		c.JSON(http.StatusOK, gin.H{"status": "ok", "db": one})
	})
	return r
}

func newEchoServer(pool *pgxpool.Pool) *echo.Echo {
	e := echo.New()
	e.GET("/healthz", func(c echo.Context) error {
		var one int
		if err := pool.QueryRow(c.Request().Context(), "SELECT 1").Scan(&one); err != nil {
			return c.JSON(http.StatusServiceUnavailable, map[string]string{"error": err.Error()})
		}
		return c.JSON(http.StatusOK, map[string]any{"status": "ok", "db": one})
	})
	return e
}

func newFiberApp(pool *pgxpool.Pool) *fiber.App {
	app := fiber.New()
	app.Get("/healthz", func(c *fiber.Ctx) error {
		var one int
		if err := pool.QueryRow(c.UserContext(), "SELECT 1").Scan(&one); err != nil {
			return c.Status(fiber.StatusServiceUnavailable).JSON(fiber.Map{"error": err.Error()})
		}
		return c.JSON(fiber.Map{"status": "ok", "db": one})
	})
	return app
}

func main() {
	ctx := context.Background()
	if err := examplePgxPool(ctx); err != nil {
		log.Fatal(err)
	}
	if err := exampleDatabaseSQL(ctx); err != nil {
		log.Fatal(err)
	}
	if err := exampleGORM(ctx); err != nil {
		log.Fatal(err)
	}
	_ = newGinRouter
	_ = newEchoServer
	_ = newFiberApp
	_ = NewUserQueries
}
