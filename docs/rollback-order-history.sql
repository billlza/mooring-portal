-- Run with the portal stopped and stop on the first SQL error.
BEGIN IMMEDIATE;
CREATE TEMP TABLE rollback_order_history_guard (safe INTEGER NOT NULL CHECK (safe = 1));
INSERT OR ROLLBACK INTO rollback_order_history_guard
SELECT (SELECT user_version FROM pragma_user_version) = 11
   AND NOT EXISTS (SELECT 1 FROM orders
                   WHERE superseded <> 0 OR received_amount IS NOT NULL OR received_currency IS NOT NULL)
   AND NOT EXISTS (SELECT 1 FROM stray_payments WHERE order_reference IS NOT NULL);
DROP TABLE rollback_order_history_guard;
DROP INDEX orders_pending_once;
ALTER TABLE orders DROP COLUMN received_currency;
ALTER TABLE orders DROP COLUMN received_amount;
ALTER TABLE orders DROP COLUMN superseded;
ALTER TABLE stray_payments DROP COLUMN order_reference;
CREATE UNIQUE INDEX orders_pending_once ON orders (account_id, plan)
         WHERE state = 'pending';
PRAGMA user_version = 10;
COMMIT;
