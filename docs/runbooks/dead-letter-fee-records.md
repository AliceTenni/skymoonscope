# Dead-letter fee record recovery

The fee collector persists overflowed dead-letter fee samples in
`dead_letter_fee_records`. These rows are not replayed automatically. The
`dead_letter_fee_records_unprocessed` Prometheus gauge reports the number of
persisted rows that still need operator attention.

## Detect and inspect

Check the metric and configure an alert for any non-zero value:

```promql
dead_letter_fee_records_unprocessed > 0
```

Inspect the records and their final write errors in the fee database:

```sql
SELECT id, ledger_sequence, attempts, last_error, enqueued_at, dropped_at
FROM dead_letter_fee_records
ORDER BY dropped_at, id;
```

## Manual recovery

1. Stop fee collection on all instances and take a backup of the SQLite
   database configured by `DATABASE_URL`.
2. Inspect `last_error` and resolve the underlying database or data issue.
3. Check whether the ledger sequence already exists in `ledger_fee_samples`.
   If it does, compare the stored fields with the dead-letter row before
   proceeding.
4. Replay the row into the normal fee-sample table. Preserve all sample
   columns and use the dead-letter `id` to select the source row:

   ```sql
   INSERT INTO ledger_fee_samples (
       ledger_sequence, collected_at, base_reserve, base_fee, max_fee,
       fee_charged, transaction_count, ledger_close_time
   )
   SELECT
       ledger_sequence, collected_at, base_reserve, base_fee, max_fee,
       fee_charged, transaction_count, ledger_close_time
   FROM dead_letter_fee_records
   WHERE id = <dead_letter_id>
   ON CONFLICT(ledger_sequence) DO UPDATE SET
       collected_at = excluded.collected_at,
       base_reserve = excluded.base_reserve,
       base_fee = excluded.base_fee,
       max_fee = excluded.max_fee,
       fee_charged = excluded.fee_charged,
       transaction_count = excluded.transaction_count,
       ledger_close_time = excluded.ledger_close_time;
   ```

5. Verify the recovered row in `ledger_fee_samples`, then delete only that
   dead-letter row:

   ```sql
   DELETE FROM dead_letter_fee_records WHERE id = <dead_letter_id>;
   ```

6. Restart collection and confirm the Prometheus gauge decreases. Keep the
   database backup until recovery is verified.
