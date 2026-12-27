INSERT INTO cust (id, email) VALUES (1, 'a@example.com'), (2, 'b@example.com');
INSERT INTO ord (id, cid, amount) VALUES (100, 1, 12.5), (101, 2, 7.25), (102, 1, NULL);
INSERT INTO customers (id, name, balance, kind, created) VALUES (1, 'Alice', 100.50, 'A', GETDATE()), (2, 'Bob', NULL, 'B', GETDATE());
INSERT INTO audit_log (id, payload, size_bytes, flag, ratio, guid) VALUES (1, 'hello', 5, 1, 0.5, '0FA7C6BE');
