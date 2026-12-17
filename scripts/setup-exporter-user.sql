-- Setup script for mariadb_exporter user
-- Run this script as root or a user with GRANT privileges
--
-- For socket connection (recommended):
--   mariadb -uroot -p < setup-exporter-user.sql
--
-- This creates a secure exporter user with minimal privileges

-- Create user for local socket connection with connection limit
CREATE USER IF NOT EXISTS 'exporter'@'localhost' IDENTIFIED BY '' WITH MAX_USER_CONNECTIONS 3;

-- Grant minimal required permissions
-- SELECT: Read table data and system tables
-- PROCESS: View server processes (SHOW PROCESSLIST)
-- REPLICATION CLIENT: View the binary logs (SHOW BINARY LOGS); the server lists it as
--   BINLOG MONITOR
-- REPLICA MONITOR: View replication status (SHOW REPLICA STATUS, SHOW ALL SLAVES STATUS);
--   needed since MariaDB 10.5.9, and without it the replication collector publishes
--   nothing
GRANT SELECT, PROCESS, REPLICATION CLIENT, REPLICA MONITOR ON *.* TO 'exporter'@'localhost';

-- Apply changes
FLUSH PRIVILEGES;

-- Verify the user was created correctly
SELECT User, Host, max_user_connections
FROM mysql.user
WHERE User = 'exporter' AND Host = 'localhost';

-- Show granted privileges
SHOW GRANTS FOR 'exporter'@'localhost';
