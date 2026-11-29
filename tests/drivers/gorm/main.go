// GORM (over pgx) against Chronos: AutoMigrate makes the tables (it reads the catalog to see what exists), then
// typed columns, an association, a transaction and a unique violation's SQLSTATE.
package main

import (
	"errors"
	"fmt"
	"os"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
	"gorm.io/driver/postgres"
	"gorm.io/gorm"
	"gorm.io/gorm/logger"
)

type DrvGormAuthor struct {
	ID     uint   `gorm:"primaryKey"`
	Email  string `gorm:"uniqueIndex;not null"`
	Score  *float64
	Active bool `gorm:"default:true"`
	Joined *time.Time
	Posts  []DrvGormPost `gorm:"foreignKey:AuthorID;constraint:OnDelete:CASCADE"`
}

type DrvGormPost struct {
	ID       uint   `gorm:"primaryKey"`
	Title    string `gorm:"not null"`
	AuthorID uint
}

func must(err error) {
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func check(ok bool, what string) {
	if !ok {
		fmt.Fprintln(os.Stderr, "wrong:", what)
		os.Exit(1)
	}
}

func main() {
	url := os.Getenv("CHRONOS_URL")
	if url == "" {
		url = "postgres://tester@127.0.0.1:5433/main"
	}
	db, err := gorm.Open(postgres.Open(url), &gorm.Config{Logger: logger.Default.LogMode(logger.Silent)})
	must(err)
	must(db.Migrator().DropTable(&DrvGormPost{}, &DrvGormAuthor{}))
	must(db.AutoMigrate(&DrvGormAuthor{}, &DrvGormPost{}))
	// a second AutoMigrate reads the tables back and finds them as they should be
	must(db.AutoMigrate(&DrvGormAuthor{}, &DrvGormPost{}))

	score := 9.5
	joined := time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC)
	ada := DrvGormAuthor{Email: "ada@example.com", Score: &score, Joined: &joined,
		Posts: []DrvGormPost{{Title: "one"}, {Title: "two"}}}
	must(db.Create(&ada).Error)
	check(ada.ID == 1, "the generated id")

	var got DrvGormAuthor
	must(db.Preload("Posts").First(&got, ada.ID).Error)
	check(got.Email == "ada@example.com" && got.Score != nil && *got.Score == 9.5, "email and score")
	check(got.Active && got.Joined != nil && got.Joined.Equal(joined), "default and timestamp")
	check(len(got.Posts) == 2, "two posts")

	var n int64
	must(db.Model(&DrvGormPost{}).Where("author_id = ?", ada.ID).Count(&n).Error)
	check(n == 2, "count by a parameter")

	rollback := errors.New("roll back")
	err = db.Transaction(func(tx *gorm.DB) error {
		must(tx.Create(&DrvGormAuthor{Email: "gone@example.com"}).Error)
		return rollback
	})
	check(errors.Is(err, rollback), "the transaction's own error")
	must(db.Transaction(func(tx *gorm.DB) error { return tx.Create(&DrvGormAuthor{Email: "kept@example.com"}).Error }))
	var emails []string
	must(db.Model(&DrvGormAuthor{}).Order("id").Pluck("email", &emails).Error)
	check(len(emails) == 2 && emails[0] == "ada@example.com" && emails[1] == "kept@example.com", "rolled back and kept")

	err = db.Create(&DrvGormAuthor{Email: "ada@example.com"}).Error
	var pe *pgconn.PgError
	check(errors.As(err, &pe) && pe.Code == "23505", fmt.Sprintf("unique violation, got %v", err))

	must(db.Migrator().DropTable(&DrvGormPost{}, &DrvGormAuthor{}))
	fmt.Println("ok")
}
