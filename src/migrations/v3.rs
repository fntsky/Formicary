use rusqlite::Transaction;

pub fn up(transaction: &Transaction<'_>) -> rusqlite::Result<()> {
    transaction.execute_batch(
        "CREATE TABLE integration_settings (
            name TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )
}
