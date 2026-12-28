# Mash DB - Feature Roadmap

## Current Features (Implemented) ✅

### Core Database Features
- **CRUD Operations**: INSERT, SELECT, UPDATE, DELETE
- **B-Tree Indexing**: Efficient indexing on id, username, and email
- **Disk Persistence**: Binary serialization with automatic save
- **Paged Storage**: Memory management with page-based architecture
- **SQL Parser**: Token-based parser supporting various SQL commands

### Query Capabilities
- **SELECT Queries**:
  - `SELECT *` - Select all columns
  - `SELECT column1, column2` - Select specific columns
  - `SELECT WHERE` - Shorthand for SELECT * WHERE
  - **`ORDER BY`** ✅ - Sort results by column (ASC/DESC)
  - **`LIMIT`** ✅ - Restrict result count
  - **`OFFSET`** ✅ - Skip first N rows for pagination
  - **`DISTINCT`** ✅ - Remove duplicate rows from results
  
- **WHERE Clause Operators**:
  - Equality: `=`, `!=`
  - Comparison: `>`, `<`, `>=`, `<=`
  - Logical: `AND`, `OR`
  - Multiple conditions with operator precedence

- **INSERT Formats**:
  - Simple: `INSERT id username email`
  - Full SQL: `INSERT INTO table VALUES (id, 'username', 'email')`

- **UPDATE Operations**:
  - `UPDATE table SET column = value WHERE id = n`

- **DELETE Operations**:
  - `DELETE WHERE id = n` - Delete by id
  - `DELETE WHERE column = value` - Delete by any column
  - `DELETE ALL` - Clear entire table

### Technical Features
- **Multi-Index Support**: Simultaneous indexing on multiple columns
- **Input Flexibility**: Supports both quoted strings and unquoted identifiers
- **Error Handling**: Comprehensive error messages
- **Data Validation**: Column size limits and duplicate ID prevention
- **REPL Interface**: Interactive command-line interface
- **Result Sorting**: Efficient in-memory sorting for ORDER BY
- **Pagination Support**: LIMIT/OFFSET for result set pagination

---

## Planned Features - Phase 1 (Core Enhancements)

### 1. Advanced Indexing
- ✅ **Composite Indexes**: Index on multiple columns; a composite index matches a predicate on its leftmost column
- ✅ **Index Statistics**: `SHOW INDEX STATS` reports per-session index usage (not persisted)
- ✅ **Arbitrary columns**: `CREATE INDEX name ON table (column)` builds a persisted lookup index. Equality on that column uses the index when the value is not numeric. Composite indexes still match their leftmost column.
- **Index Optimization**: Automatic index rebalancing (planned)
- **Priority**: HIGH
- **Estimated Effort**: 2-3 weeks

### 2. Transaction Support
- **ACID Compliance**: Atomic, Consistent, Isolated, Durable operations
- **BEGIN/COMMIT/ROLLBACK**: Transaction control
- **Write-Ahead Logging (WAL)**: Crash recovery
  - ✅ **Slice A: WAL crash recovery**: Inside a transaction, the table file and schema file are imaged in the WAL before their first change. On startup, a transaction with no commit or rollback marker is undone from those images. Exit with an open transaction skips the checkpoint, so the next start rolls it back. Limitations: undo is per table file, not per row; autocommit writes are not covered; metadata files (defaults, notnull, types, constraints, indexes) are not covered; a crash between COMMIT's table saves and the commit marker undoes a committed transaction.
  - Remaining: isolation/atomicity of inline saves, metadata coverage, per-row images
- **Priority**: HIGH
- **Estimated Effort**: 3-4 weeks

### 3. Enhanced Query Features ✅ COMPLETED
- ✅ **ORDER BY**: Sort results by columns
  - `SELECT * WHERE id > 1 ORDER BY username ASC`
  - Supports ASC and DESC for ascending/descending order
  - Works with all column types (id, username, email)
- ✅ **LIMIT/OFFSET**: Pagination support
  - `SELECT * LIMIT 10 OFFSET 20`
  - Enables efficient pagination for large result sets
  - Can be combined with ORDER BY for sorted pagination
- ✅ **DISTINCT**: Remove duplicate results
  - `SELECT DISTINCT username`
  - `SELECT DISTINCT * WHERE id > 2`
  - Uses HashSet for efficient deduplication
  - Works with all columns and can be combined with WHERE, ORDER BY, LIMIT
- **Status**: ✅ COMPLETED
- **Details**:
  - Parser extended with Order, By, Asc, Desc, Limit, Offset, Distinct tokens
  - Statement enum includes distinct boolean and optional order_by, limit, offset fields
  - Implemented apply_sorting(), apply_offset_limit(), and apply_distinct() helper functions
  - All 43 unit tests passing (27 parser + 17 table tests)
  - Full integration testing complete
  - 5 comprehensive parser tests covering all ORDER BY/LIMIT/OFFSET combinations
  - All 39 unit tests passing (17 parser + 17 table + 5 new ORDER BY tests)

---

## Planned Features - Phase 2 (Advanced Queries)

### 4. JOIN Operations
- ✅ **INNER JOIN**: Match rows from multiple tables
- ✅ **LEFT/RIGHT JOIN**: Include non-matching rows
- **CROSS JOIN**: Cartesian product (planned, not found in the parser)
- **Priority**: MEDIUM

### 5. Aggregate Functions ✅ COMPLETED
- ✅ **COUNT()**: Count rows
  - `COUNT(*)` - Count all rows
  - `COUNT(column)` - Count non-null values
  - ✅ **COUNT(DISTINCT column)** - Count unique values
- ✅ **SUM()**: Sum numeric columns
- ✅ **AVG()**: Average of numeric columns
- ✅ **MIN()/MAX()**: Find minimum/maximum values
  - ✅ Supports numeric columns (id)
  - ✅ Supports string columns (username, email) with lexicographic ordering
- ✅ **GROUP BY**: Group results by column(s)
  - ✅ Single column grouping
  - ✅ Multiple column grouping (composite keys)
- ✅ **HAVING**: Filter grouped results
  - Supports all aggregate functions in conditions
  - Works with COUNT(DISTINCT) and string MIN/MAX
- **Status**: ✅ COMPLETED
- ✅ **ORDER BY on aggregate columns**: Implemented
- **Details**:
  - AggregateColumn enum with Count, Sum, Avg, Min, Max, CountDistinct variants
  - Comprehensive aggregate computation with HashSet for distinct counting
  - Parser supports all aggregate functions and HAVING clause
  - 76 unit tests passing (72 base + 4 COUNT(DISTINCT) tests)
  - Full HAVING clause integration with aggregate condition evaluation
  - MIN/MAX extended to support string columns with lexicographic comparison

### 6. Subqueries
- ✅ **IN / NOT IN** and **EXISTS / NOT EXISTS** predicates in WHERE (correlated subqueries not verified)
- **Nested SELECT** in other positions: planned
- **Priority**: LOW
- **Estimated Effort**: 2-3 weeks

---

## Planned Features - Phase 3 (Enterprise Features)

### 7. Multi-Table Support ✅ PARTIALLY COMPLETED
- ✅ **CREATE TABLE**: Dynamic table creation
  - `CREATE TABLE table_name (col1, col2, col3)`
  - Creates new table with specified columns
  - Stores table registry in HashMap<String, Table>
  - Generates .json file for persistence
- ✅ **DROP TABLE**: Remove tables
  - `DROP TABLE table_name`
  - Removes table from registry
  - Deletes corresponding .json file
  - Error handling for non-existent tables
- ✅ **ALTER TABLE**: RENAME TO, ADD COLUMN, DROP COLUMN
- [x] **Table Metadata**: Store schema information in catalog (PRIMARY KEY and UNIQUE persisted in metadata.json)
- **Status**: ✅ PARTIALLY COMPLETED (CREATE/DROP/ALTER implemented)
- **Priority**: HIGH (prerequisite for enhanced multi-table operations)
- **Estimated Effort**: 2-3 weeks for remaining features

### 8. Data Types ✅ PARTIALLY COMPLETED
- ✅ **Type System**:
  - ✅ INT, INTEGER, BIGINT, SMALLINT
  - ✅ VARCHAR, TEXT
  - ✅ BOOLEAN
  - ✅ FLOAT, DOUBLE
  - DATE, TIMESTAMP (planned)
- ✅ **Type Validation**: Enforced on INSERT and UPDATE; declared types persisted in types.json; unsupported types rejected at CREATE
- **Type Conversion**: Automatic casting where safe (planned)
- **Deferred**: DATE/TIMESTAMP, casting, typing for ALTER ADD COLUMN, rollback not restoring types
- **Priority**: HIGH
- **Estimated Effort**: 2-3 weeks

### 9. Constraints
- **PRIMARY KEY**: Enforce unique identifiers
- ✅ **FOREIGN KEY**: `RESTRICT` referential integrity on insert, update, delete, truncate, drop, and rename. No `CASCADE`, `SET NULL`, or composite keys.
- **UNIQUE**: Unique value constraints
- ✅ **NOT NULL**: Required fields (INSERT and UPDATE reject empty and `NULL` values)
- **CHECK**: Custom validation rules
- ✅ **DEFAULT**: Default column values (literal defaults applied on INSERT)
- **Priority**: MEDIUM
- **Estimated Effort**: 2-3 weeks

---

## Planned Features - Phase 4 (Performance & Scale)

### 10. Query Optimization
- **Query Planner**: Choose optimal execution path
- **Cost-Based Optimization**: Estimate query costs
- **Index Selection**: Automatically choose best index
- **Query Caching**: Cache frequently used queries
- **Priority**: MEDIUM
- **Estimated Effort**: 3-4 weeks

### 11. Concurrency Control
- ✅ **MVCC Engine Foundation**: In-memory snapshot reads, private writes, tombstones, and write-write conflict detection; SQL transaction integration, persistence, and version cleanup remain planned
- ✅ **Row-Level Locking**: Fine-grained locks on individual rows
- ✅ **Lock Timeout Enforcement**: Configurable timeout (default 30s) to prevent indefinite blocking from stale locks; expired locks automatically cleaned up before new acquisitions
- ✅ **Deadlock Detection**: Cycle detection in wait-for graph prevents circular lock dependencies; blocks deadlock-creating acquisitions early
- ✅ **Isolation Levels**: Per-session isolation level support with four SQL-standard levels:
  - READ UNCOMMITTED (level 0): No read locks, fastest but least safe
  - READ COMMITTED (level 1): Prevents dirty reads, default level
  - REPEATABLE READ (level 2): Prevents dirty and non-repeatable reads with lock escalation
  - SERIALIZABLE (level 3): Highest safety level with full write lock escalation
- **Priority**: MEDIUM
- **Estimated Effort**: 4-5 weeks

### 12. Memory Management
- **Buffer Pool**: Intelligent page caching
- **LRU Eviction**: Cache replacement policy
- **Memory Limits**: Configurable memory usage
- **Compression**: Page-level compression
- **Priority**: MEDIUM
- **Estimated Effort**: 2-3 weeks

---

## Planned Features - Phase 5 (Advanced Features)

### 13. Full-Text Search
- **Text Indexing**: Inverted index for text search
- ✅ **LIKE Operator**: Pattern matching with `%` and `_` (implemented)
- **MATCH/AGAINST**: Full-text search queries
- **Stemming/Tokenization**: Advanced text processing
- **Priority**: LOW
- **Estimated Effort**: 3-4 weeks

### 14. Views
- ✅ **CREATE VIEW / DROP VIEW**: Virtual tables, including nested views
- **Materialized Views**: Cached query results (planned)
- **View Updates**: Update base tables through views (planned)
- **Priority**: LOW
- **Estimated Effort**: 2-3 weeks

### 15. Stored Procedures
- **CREATE PROCEDURE**: Define reusable SQL blocks
- **Parameters**: Input/output parameters
- **Control Flow**: IF/ELSE, WHILE loops
- **Priority**: LOW
- **Estimated Effort**: 4-5 weeks

---

## Planned Features - Phase 6 (Ecosystem)

### 16. Backup & Restore
- ✅ **Hot Backup**: `BACKUP` (admin only) snapshots the table files while the REPL keeps running. Limitations: single-process REPL only, snapshot taken at a statement boundary, refused inside an active transaction, no multi-process locking.
- ✅ **Point-in-Time Recovery**: `RESTORE TO <unix_seconds>` (admin only) restores the newest full snapshot taken at or before the target. Snapshot-based, not log-based (the WAL has no row payloads). Limitations: session catalog not reloaded, views and indexes not persisted, WAL behavior after restore unverified, safety-backup cleanup can remove the target backup (restore then fails before any file changes), restore refused when no accounts exist. Backup timestamps have second resolution.
- ✅ **Export/Import**: SQL dump and restore
- ✅ **Backup Compression**: Optional gzip compression controlled by durability configuration
- **Priority**: HIGH
- **Estimated Effort**: 2-3 weeks

### 17. Client Libraries
- **REST API**: HTTP interface
- **Client SDKs**: Python, Node.js, Rust clients
- **Protocol**: Binary wire protocol for efficiency
- **Connection Pooling**: Manage multiple connections
- **Priority**: MEDIUM
- **Estimated Effort**: 4-5 weeks

### 18. Monitoring & Tools
- **Performance Metrics**: Query timing, cache hit rates
- **Query Profiler**: EXPLAIN command
- **Admin Tools**: Database inspection utilities
- **Logging**: Comprehensive query and error logging
- **Priority**: MEDIUM
- **Estimated Effort**: 2-3 weeks

---

## Future Considerations

### Possible Long-Term Features
- **Replication**: Master-slave replication
- **Sharding**: Horizontal partitioning
- **Clustering**: Multi-node setup
- **Graph Queries**: Graph database capabilities
- **Time-Series Optimization**: Efficient time-series storage
- **Geospatial Data**: Location-based queries
- **JSON Support**: Store and query JSON documents

---

## Implementation Priority Matrix

### High Priority (Next 6 months)
1. Transaction Support
2. Multi-Table Support
3. Data Types
4. ORDER BY/LIMIT
5. Backup & Restore

### Medium Priority (6-12 months)
1. JOIN Operations
2. Aggregate Functions
3. Constraints
4. Query Optimization
5. Concurrency Control

### Low Priority (12+ months)
1. Subqueries
2. Full-Text Search
3. Views
4. Stored Procedures

---

## Contributing

We welcome contributions! Priority areas for community involvement:
- Test coverage improvements
- Documentation enhancements
- Performance benchmarking
- Client library development
- Bug fixes and optimizations

## Version History

- **v0.1.0** (Current): Basic CRUD, indexing, WHERE clauses with AND/OR
- **v0.2.0** (Planned): Transactions, ORDER BY, LIMIT
- **v0.3.0** (Planned): Multi-table, JOINs, aggregates
- **v1.0.0** (Target): Production-ready with ACID compliance
