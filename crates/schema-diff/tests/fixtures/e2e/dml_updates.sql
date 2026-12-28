UPDATE customers SET balance = ISNULL(balance, 0) WHERE id = 2;
UPDATE ord SET amount = ISNULL(amount, 0) WHERE id = 102;
