// Hibernate ORM 6 against Chronos: the schema made from the entities (hbm2ddl, with its sequences), typed columns,
// a relation, HQL with a parameter, a rolled-back transaction and a unique violation's SQLSTATE.
package smoke;

import jakarta.persistence.Column;
import jakarta.persistence.Entity;
import jakarta.persistence.GeneratedValue;
import jakarta.persistence.Id;
import jakarta.persistence.ManyToOne;
import jakarta.persistence.Table;
import java.math.BigDecimal;
import java.sql.SQLException;
import java.time.Instant;
import java.util.List;
import org.hibernate.SessionFactory;
import org.hibernate.cfg.Configuration;

public class HibernateSmoke {
    @Entity(name = "Author")
    @Table(name = "drv_hibernate_author")
    public static class Author {
        @Id @GeneratedValue public Long id;
        @Column(nullable = false, unique = true) public String email;
        @Column(precision = 10, scale = 2) public BigDecimal score;
        public boolean active = true;
        public Instant joined;
    }

    @Entity(name = "Post")
    @Table(name = "drv_hibernate_post")
    public static class Post {
        @Id @GeneratedValue public Long id;
        @Column(nullable = false) public String title;
        @ManyToOne public Author author;
    }

    static void check(boolean ok, String what) {
        if (!ok) {
            throw new AssertionError(what);
        }
    }

    static SQLException sqlCause(Throwable t) {
        for (; t != null; t = t.getCause()) {
            if (t instanceof SQLException s) {
                return s;
            }
        }
        return null;
    }

    public static void main(String[] args) {
        String url = System.getenv().getOrDefault("CHRONOS_JDBC_URL", "jdbc:postgresql://127.0.0.1:5433/main?user=tester");
        Configuration cfg = new Configuration()
                .addAnnotatedClass(Author.class)
                .addAnnotatedClass(Post.class)
                .setProperty("hibernate.connection.url", url)
                .setProperty("hibernate.hbm2ddl.auto", "create-drop")
                .setProperty("hibernate.show_sql", "false");
        Instant joined = Instant.parse("2026-01-02T03:04:05Z");
        try (SessionFactory sf = cfg.buildSessionFactory()) {
            Long adaId = sf.fromTransaction(s -> {
                Author a = new Author();
                a.email = "ada@example.com";
                a.score = new BigDecimal("9.50");
                a.joined = joined;
                s.persist(a);
                for (String t : new String[] {"one", "two"}) {
                    Post p = new Post();
                    p.title = t;
                    p.author = a;
                    s.persist(p);
                }
                return a.id;
            });
            sf.inSession(s -> {
                Author a = s.find(Author.class, adaId);
                check(a.email.equals("ada@example.com") && a.score.equals(new BigDecimal("9.50")), "email and score");
                check(a.active && a.joined.equals(joined), "boolean and timestamp");
                List<String> titles = s.createSelectionQuery(
                        "select p.title from Post p where p.author.email = :e order by p.title", String.class)
                        .setParameter("e", "ada@example.com").getResultList();
                check(titles.equals(List.of("one", "two")), "titles by HQL, got " + titles);
            });
            try {
                sf.inTransaction(s -> {
                    Author a = new Author();
                    a.email = "gone@example.com";
                    s.persist(a);
                    s.flush();
                    throw new IllegalStateException("roll back");
                });
                check(false, "the transaction threw");
            } catch (IllegalStateException expected) {
                // rolled back
            }
            try {
                sf.inTransaction(s -> {
                    Author a = new Author();
                    a.email = "ada@example.com";
                    s.persist(a);
                });
                check(false, "a duplicate email is refused");
            } catch (RuntimeException e) {
                SQLException sql = sqlCause(e);
                check(sql != null && "23505".equals(sql.getSQLState()), "unique violation, got " + e);
            }
            long n = sf.fromSession(s -> s.createSelectionQuery("select count(*) from Author", Long.class).getSingleResult());
            check(n == 1, "one author left, got " + n);
        }
        System.out.println("ok");
    }
}
