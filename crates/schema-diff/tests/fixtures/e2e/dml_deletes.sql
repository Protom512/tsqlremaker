INSERT INTO audit_log (id, payload, size_bytes, flag, ratio, guid) VALUES (2, NULL, 1, 0, 0.1, 'B7E21C90');
DELETE FROM audit_log WHERE ISNULL(payload, '') = '';
