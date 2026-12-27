SET ROLE acme;
INSERT INTO invoices (customer, amount) VALUES ('Initech', 1200.00), ('Hooli', 99.50);

SET ROLE globex;
INSERT INTO invoices (customer, amount) VALUES ('Umbrella', 5000.00);

SELECT tenant, customer, amount FROM invoices;
--  globex | Umbrella | 5000.00              <- acme's two rows do not exist for globex

INSERT INTO invoices (tenant, customer, amount) VALUES ('acme', 'Forged', 1);
--  ERROR: new row violates row-level security policy for table "invoices"

UPDATE invoices SET locked = true;   -- UPDATE 1
UPDATE invoices SET amount = 0;      -- UPDATE 0: the restrictive policy hides locked rows

SELECT platform_revenue();
--  ERROR: permission denied for function platform_revenue

SET ROLE acme;
SELECT platform_revenue();           -- 6299.50: every tenant, through the definer's rights
SELECT count(*) FROM invoices;       -- 2: back to acme's own rows
