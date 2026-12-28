CREATE TABLE customers (
    id INT NOT NULL,
    name VARCHAR(100) NOT NULL,
    balance DECIMAL(12, 2),
    active BIT NOT NULL DEFAULT 1,
    created DATETIME DEFAULT GETDATE(),
    kind CHAR(1) NOT NULL,
    CONSTRAINT pk_customers PRIMARY KEY (id),
    CONSTRAINT uq_customers_name UNIQUE (name),
    CONSTRAINT ck_customers_kind CHECK (kind IN ('A', 'B'))
);
CREATE TABLE cust (
    id INT NOT NULL PRIMARY KEY,
    email VARCHAR(120)
);
CREATE TABLE ord (
    id INT NOT NULL PRIMARY KEY,
    cid INT NOT NULL,
    amount FLOAT,
    CONSTRAINT fk_ord_cust FOREIGN KEY (cid) REFERENCES cust (id)
);
CREATE TABLE audit_log (
    id BIGINT NOT NULL PRIMARY KEY,
    payload TEXT,
    size_bytes SMALLINT,
    flag TINYINT,
    ratio REAL,
    guid UNIQUEIDENTIFIER
);
