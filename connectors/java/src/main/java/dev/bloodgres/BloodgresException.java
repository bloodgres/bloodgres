package dev.bloodgres;

import java.util.Objects;

/**
 * Exception raised when Bloodgres returns a PostgreSQL {@code ErrorResponse} or encounters
 * a wire-protocol error.
 */
public class BloodgresException extends RuntimeException {

    private static final long serialVersionUID = 1L;

    private final String sqlState;
    private final String serverMessage;
    private final String detail;
    private final String hint;
    private final String severity;

    public BloodgresException(String sqlState, String message) {
        this(sqlState, message, null, null, "ERROR");
    }

    public BloodgresException(
            String sqlState,
            String message,
            String detail,
            String hint,
            String severity) {
        super(formatMessage(sqlState, message, detail, hint));
        this.sqlState = sqlState != null ? sqlState : "XX000";
        this.serverMessage = message != null ? message : "";
        this.detail = detail;
        this.hint = hint;
        this.severity = severity != null ? severity : "ERROR";
    }

    public BloodgresException(String sqlState, String message, Throwable cause) {
        super(formatMessage(sqlState, message, null, null), cause);
        this.sqlState = sqlState != null ? sqlState : "XX000";
        this.serverMessage = message != null ? message : "";
        this.detail = null;
        this.hint = null;
        this.severity = "ERROR";
    }

    private static String formatMessage(
            String sqlState,
            String message,
            String detail,
            String hint) {
        StringBuilder sb = new StringBuilder();
        sb.append('[').append(sqlState != null ? sqlState : "XX000").append("] ");
        sb.append(message != null ? message : "Bloodgres error");
        if (detail != null && !detail.isEmpty()) {
            sb.append(" (detail: ").append(detail).append(')');
        }
        if (hint != null && !hint.isEmpty()) {
            sb.append(" (hint: ").append(hint).append(')');
        }
        return sb.toString();
    }

    /** PostgreSQL 5-character SQLSTATE code (e.g. {@code "57014"}, {@code "28P01"}, {@code "23505"}). */
    public String sqlState() {
        return sqlState;
    }

    /** JavaBeans alias for {@link #sqlState()}. */
    public String getSqlState() {
        return sqlState;
    }

    /** Raw error message returned by Bloodgres (PG field {@code M}). */
    public String serverMessage() {
        return serverMessage;
    }

    /** Optional error detail (PG field {@code D}), or {@code null}. */
    public String detail() {
        return detail;
    }

    /** Optional error hint (PG field {@code H}), or {@code null}. */
    public String hint() {
        return hint;
    }

    /** Error severity (e.g. {@code "ERROR"}, {@code "FATAL"}). */
    public String severity() {
        return severity;
    }

    @Override
    public boolean equals(Object o) {
        if (this == o) {
            return true;
        }
        if (!(o instanceof BloodgresException)) {
            return false;
        }
        BloodgresException that = (BloodgresException) o;
        return Objects.equals(sqlState, that.sqlState)
                && Objects.equals(serverMessage, that.serverMessage);
    }

    @Override
    public int hashCode() {
        return Objects.hash(sqlState, serverMessage);
    }
}
