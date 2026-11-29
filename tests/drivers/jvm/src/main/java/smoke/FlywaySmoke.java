// Flyway against Chronos: in a schema of its own (Flyway makes it), two migrations applied in order (each in a
// transaction, under Flyway's advisory lock, recorded in flyway_schema_history), nothing to do the second time,
// validate, then the migrated table in use.
package smoke;

import java.math.BigDecimal;
import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Statement;
import org.flywaydb.core.Flyway;
import org.flywaydb.core.api.output.MigrateResult;

public class FlywaySmoke {
    static void check(boolean ok, String what) {
        if (!ok) {
            throw new AssertionError(what);
        }
    }

    public static void main(String[] args) throws Exception {
        String url = System.getenv().getOrDefault("CHRONOS_JDBC_URL", "jdbc:postgresql://127.0.0.1:5433/main?user=tester");
        try (Connection c = DriverManager.getConnection(url); Statement s = c.createStatement()) {
            s.execute("drop schema if exists drv_flyway cascade");
        }
        Flyway flyway = Flyway.configure().dataSource(url, null, null).schemas("drv_flyway").load();
        MigrateResult first = flyway.migrate();
        check(first.success && first.migrationsExecuted == 2, "two migrations applied, got " + first.migrationsExecuted);
        check("2".equals(first.targetSchemaVersion), "at version 2, got " + first.targetSchemaVersion);
        MigrateResult again = flyway.migrate();
        check(again.migrationsExecuted == 0, "nothing to do the second time, got " + again.migrationsExecuted);
        flyway.validate();
        // (applied() also has the row that says Flyway made the schema)
        check("2".equals(flyway.info().current().getVersion().getVersion()), "info says version 2");
        check(flyway.info().pending().length == 0, "nothing pending in info");

        try (Connection c = DriverManager.getConnection(url)) {
            try (PreparedStatement p = c.prepareStatement("insert into drv_flyway.drv_flyway_account (email, balance) values (?, ?)")) {
                p.setString(1, "ada@example.com");
                p.setBigDecimal(2, new BigDecimal("10.50"));
                check(p.executeUpdate() == 1, "one row");
            }
            try (Statement s = c.createStatement();
                    ResultSet r = s.executeQuery("select balance, created_at is not null from drv_flyway.drv_flyway_account")) {
                check(r.next() && r.getBigDecimal(1).equals(new BigDecimal("10.50")) && r.getBoolean(2), "row as written");
            }
            try (PreparedStatement p = c.prepareStatement("insert into drv_flyway.drv_flyway_account (email) values (?)")) {
                p.setString(1, "ada@example.com");
                p.executeUpdate();
                check(false, "a duplicate email is refused");
            } catch (SQLException e) {
                check("23505".equals(e.getSQLState()), "unique violation, got " + e.getSQLState());
            }
            try (Statement s = c.createStatement()) {
                s.execute("drop schema drv_flyway cascade");
            }
        }
        System.out.println("ok");
    }
}
