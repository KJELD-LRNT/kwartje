-- Optional budget per project: hours (minutes) and/or an amount (cents,
-- excl. VAT). Shown as progress on the project page; nothing is enforced.
ALTER TABLE projects ADD COLUMN budget_minutes INTEGER CHECK (budget_minutes IS NULL OR budget_minutes > 0);
ALTER TABLE projects ADD COLUMN budget_cents INTEGER CHECK (budget_cents IS NULL OR budget_cents > 0);
