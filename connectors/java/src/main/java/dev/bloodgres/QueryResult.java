package dev.bloodgres;

import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Immutable result of a PostgreSQL Simple Query executed over {@link BloodgresConnection}.
 */
public final class QueryResult {

    private final List<String> columns;
    private final List<Integer> columnTypeOids;
    private final List<List<String>> rows;
    private final String commandTag;

    public QueryResult(
            List<String> columns,
            List<Integer> columnTypeOids,
            List<List<String>> rows,
            String commandTag) {
        this.columns = Collections.unmodifiableList(new ArrayList<>(columns));
        this.columnTypeOids = Collections.unmodifiableList(new ArrayList<>(columnTypeOids));
        List<List<String>> copiedRows = new ArrayList<>(rows.size());
        for (List<String> row : rows) {
            copiedRows.add(Collections.unmodifiableList(new ArrayList<>(row)));
        }
        this.rows = Collections.unmodifiableList(copiedRows);
        this.commandTag = commandTag != null ? commandTag : "";
    }

    /** Column names from {@code RowDescription}, empty for statements that return no rows. */
    public List<String> columns() {
        return columns;
    }

    /** PostgreSQL type OIDs for each column. */
    public List<Integer> columnTypeOids() {
        return columnTypeOids;
    }

    /** Returned rows as lists of text-formatted values ({@code null} represents SQL {@code NULL}). */
    public List<List<String>> rows() {
        return rows;
    }

    /** Number of returned rows. */
    public int rowCount() {
        return rows.size();
    }

    /** PostgreSQL {@code CommandComplete} tag (e.g. {@code "SELECT 2"}, {@code "INSERT 0 1"}). */
    public String commandTag() {
        return commandTag;
    }

    /** Convenience accessor returning the first column of the first row. */
    public String scalar() {
        if (rows.isEmpty() || rows.get(0).isEmpty()) {
            throw new IllegalStateException("Query returned no scalar value (commandTag=" + commandTag + ")");
        }
        return rows.get(0).get(0);
    }

    /** Materializes rows as column-name-keyed maps preserving column order and SQL {@code NULL}s. */
    public List<Map<String, String>> rowsAsMaps() {
        List<Map<String, String>> mapped = new ArrayList<>(rows.size());
        for (List<String> row : rows) {
            Map<String, String> entry = new LinkedHashMap<>(columns.size());
            for (int i = 0; i < columns.size() && i < row.size(); i++) {
                entry.put(columns.get(i), row.get(i));
            }
            mapped.add(Collections.unmodifiableMap(entry));
        }
        return Collections.unmodifiableList(mapped);
    }

    @Override
    public String toString() {
        return "QueryResult{columns=" + columns
                + ", rowCount=" + rows.size()
                + ", commandTag='" + commandTag + "'}";
    }
}
