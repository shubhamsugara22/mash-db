#![allow(unused_variables)]

// All `println!` output in this crate is routed through `emit`. When a capture
// is active (see `Engine::execute_line`) the text is collected into a String
// instead of being written to stdout, so the same executor can serve both the
// REPL and programmatic callers such as an HTTP server.
thread_local! {
    static CAPTURE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn emit(text: String) {
    CAPTURE.with(|capture| match capture.borrow_mut().as_mut() {
        Some(buffer) => {
            buffer.push_str(&text);
            buffer.push('\n');
        }
        None => ::std::println!("{}", text),
    });
}

macro_rules! println {
    () => {
        $crate::emit(String::new())
    };
    ($($arg:tt)*) => {
        $crate::emit(format!($($arg)*))
    };
}

use db_manager::DatabaseManager;
use persistence::{DurabilityConfig, LogEntry, WriteAheadLog};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;

mod auth;
mod column;
mod pager;
mod parser;
mod parser_tests;
mod table;

use table::{Row, Table};

mod backup;
mod db_manager;
mod persistence;
mod server;
// Struct to represent a joined row with data from both tables
#[derive(Debug, Clone)]
struct JoinedRow {
    left_id: u32,
    left_username: String,
    left_email: String,
    right_id: Option<u32>,
    right_username: Option<String>,
    right_email: Option<String>,
}

impl JoinedRow {
    fn from_left_only(left: &Row) -> Self {
        JoinedRow {
            left_id: left.id,
            left_username: left.username.clone(),
            left_email: left.email.clone(),
            right_id: None,
            right_username: None,
            right_email: None,
        }
    }

    fn from_both(left: &Row, right: &Row) -> Self {
        JoinedRow {
            left_id: left.id,
            left_username: left.username.clone(),
            left_email: left.email.clone(),
            right_id: Some(right.id),
            right_username: Some(right.username.clone()),
            right_email: Some(right.email.clone()),
        }
    }
}

// P² streaming quantile estimator for a single quantile `p` (one-pass, constant memory)
struct P2Estimator {
    p: f64,
    count: usize,
    buffer: Vec<f64>,    // store first 5 values
    q: [f64; 5],         // heights
    n: [usize; 5],       // positions
    n_desired: [f64; 5], // desired positions
}

impl P2Estimator {
    fn new(p: f64) -> Self {
        P2Estimator {
            p,
            count: 0,
            buffer: Vec::with_capacity(5),
            q: [0.0; 5],
            n: [0; 5],
            n_desired: [0.0; 5],
        }
    }

    fn initialize_from_buffer(&mut self) {
        self.buffer
            .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for i in 0..5 {
            self.q[i] = self.buffer[i];
            self.n[i] = i + 1;
        }
        self.update_desired_positions();
    }

    fn update_desired_positions(&mut self) {
        if self.count < 1 {
            return;
        }
        let pi = [0.0, self.p / 2.0, self.p, (1.0 + self.p) / 2.0, 1.0];
        for i in 0..5 {
            self.n_desired[i] = 1.0 + (self.count as f64 - 1.0) * pi[i];
        }
    }

    fn add(&mut self, x: f64) {
        self.count += 1;
        if self.count <= 5 {
            self.buffer.push(x);
            if self.count == 5 {
                self.initialize_from_buffer();
            }
            return;
        }

        // count >=6 now
        // find k: index such that q[k] <= x < q[k+1]
        let k = if x < self.q[0] {
            0
        } else if x >= self.q[4] {
            3 // we'll increment markers 4..4 later
        } else {
            let mut kk = 0;
            for i in 0..4 {
                if x >= self.q[i] && x < self.q[i + 1] {
                    kk = i;
                    break;
                }
            }
            kk
        };

        // Update marker positions
        if x < self.q[0] {
            self.q[0] = x;
            self.n[0] = 1;
        } else if x > self.q[4] {
            self.q[4] = x;
            self.n[4] = self.count;
        }
        // increment n for markers > k
        for i in (k + 1)..5 {
            self.n[i] += 1;
        }
        // desired positions
        self.update_desired_positions();

        // adjust heights for i = 1..3
        for i in 1..4 {
            let d = self.n_desired[i] - (self.n[i] as f64);
            if (d >= 1.0 && (self.n[i + 1] - self.n[i]) > 1)
                || (d <= -1.0 && (self.n[i] - self.n[i - 1]) > 1)
            {
                let sign = if d > 0.0 { 1 } else { -1 };
                let ni = self.n[i] as f64;
                let nim1 = self.n[i - 1] as f64;
                let nip1 = self.n[i + 1] as f64;
                let qi = self.q[i];
                let qim1 = self.q[i - 1];
                let qip1 = self.q[i + 1];
                let d_f = sign as f64;

                let denom = nip1 - nim1;
                let delta = (d_f / denom)
                    * ((ni - nim1 + d_f) * (qip1 - qi) / (nip1 - ni)
                        + (nip1 - ni - d_f) * (qi - qim1) / (ni - nim1));

                let q_new = qi + delta;
                if q_new > qim1 && q_new < qip1 {
                    self.q[i] = q_new;
                } else {
                    // linear
                    if sign > 0 {
                        self.q[i] = qi + (qip1 - qi) / (nip1 - ni);
                    } else {
                        self.q[i] = qi + (qim1 - qi) / (nim1 - ni);
                    }
                }
                self.n[i] = ((self.n[i] as isize) + sign) as usize;
            }
        }
    }

    fn result(&self) -> Option<f64> {
        if self.count == 0 {
            None
        } else if self.count < 5 {
            // exact on buffer
            let mut b = self.buffer.clone();
            b.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let m = b.len();
            if m == 0 {
                None
            } else {
                let p = self.p;
                let rank = p * (m as f64 - 1.0);
                let lower = rank.floor() as usize;
                let upper = rank.ceil() as usize;
                if lower == upper {
                    Some(b[lower])
                } else {
                    let frac = rank - (lower as f64);
                    Some(b[lower] + frac * (b[upper] - b[lower]))
                }
            }
        } else {
            Some(self.q[2])
        }
    }
}

// Helper struct to represent aggregate functions and their values
#[derive(Debug, Clone)]
enum AggregateColumn {
    Regular(String),
    Count(Option<String>), // None for COUNT(*), Some(col) for COUNT(col)
    CountDistinct(String), // COUNT(DISTINCT col)
    Sum(String),
    Avg(String),
    Min(String),
    Max(String),
    StringAgg(String, String),
    Median(String),
    Mode(String),
    Variance(String),
    StddevPop(String),
    StddevSamp(String),
    VarSamp(String),
    PercentileCont(String, String),
    PercentileDisc(String, String),
    ApproxPercentile(String, String),
    Corr(String, String),
}

impl AggregateColumn {
    fn from_col_string(col: &str) -> AggregateColumn {
        if col.starts_with("count(") && col.ends_with(")") {
            let inner = &col[6..col.len() - 1];
            if inner == "*" {
                AggregateColumn::Count(None)
            } else if let Some(col_name) = inner.strip_prefix("distinct ") {
                AggregateColumn::CountDistinct(col_name.to_string())
            } else {
                AggregateColumn::Count(Some(inner.to_string()))
            }
        } else if col.starts_with("sum(") && col.ends_with(")") {
            let inner = &col[4..col.len() - 1];
            AggregateColumn::Sum(inner.to_string())
        } else if col.starts_with("avg(") && col.ends_with(")") {
            let inner = &col[4..col.len() - 1];
            AggregateColumn::Avg(inner.to_string())
        } else if col.starts_with("min(") && col.ends_with(")") {
            let inner = &col[4..col.len() - 1];
            AggregateColumn::Min(inner.to_string())
        } else if col.starts_with("max(") && col.ends_with(")") {
            let inner = &col[4..col.len() - 1];
            AggregateColumn::Max(inner.to_string())
        } else if col.starts_with("string_agg(") && col.ends_with(")") {
            let inner = &col[11..col.len() - 1];
            // expect expr,sep
            let parts: Vec<&str> = inner.split(',').collect();
            if parts.len() == 2 {
                AggregateColumn::StringAgg(parts[0].to_string(), parts[1].to_string())
            } else {
                AggregateColumn::Regular(col.to_string())
            }
        } else if col.starts_with("median(") && col.ends_with(")") {
            let inner = &col[7..col.len() - 1];
            AggregateColumn::Median(inner.to_string())
        } else if col.starts_with("percentile_cont(") && col.ends_with(")") {
            let inner = &col[16..col.len() - 1];
            let parts: Vec<&str> = inner.split(',').map(|s| s.trim()).collect();
            if parts.len() == 2 {
                AggregateColumn::PercentileCont(parts[0].to_string(), parts[1].to_string())
            } else {
                AggregateColumn::Regular(col.to_string())
            }
        } else if col.starts_with("percentile_disc(") && col.ends_with(")") {
            let inner = &col[16..col.len() - 1];
            let parts: Vec<&str> = inner.split(',').map(|s| s.trim()).collect();
            if parts.len() == 2 {
                AggregateColumn::PercentileDisc(parts[0].to_string(), parts[1].to_string())
            } else {
                AggregateColumn::Regular(col.to_string())
            }
        } else if col.starts_with("approx_percentile(") && col.ends_with(")") {
            let inner = &col[17..col.len() - 1];
            let parts: Vec<&str> = inner.split(',').map(|s| s.trim()).collect();
            if parts.len() == 2 {
                AggregateColumn::ApproxPercentile(parts[0].to_string(), parts[1].to_string())
            } else {
                AggregateColumn::Regular(col.to_string())
            }
        } else if col.starts_with("mode(") && col.ends_with(")") {
            let inner = &col[5..col.len() - 1];
            AggregateColumn::Mode(inner.to_string())
        } else if col.starts_with("variance(") && col.ends_with(")") {
            let inner = &col[9..col.len() - 1];
            AggregateColumn::Variance(inner.to_string())
        } else if col.starts_with("stddev_pop(") && col.ends_with(")") {
            let inner = &col[11..col.len() - 1];
            AggregateColumn::StddevPop(inner.to_string())
        } else if col.starts_with("stddev_samp(") && col.ends_with(")") {
            let inner = &col[12..col.len() - 1];
            AggregateColumn::StddevSamp(inner.to_string())
        } else if col.starts_with("stddev(") && col.ends_with(")") {
            // STDDEV alias maps to sample stddev
            let inner = &col[7..col.len() - 1];
            AggregateColumn::StddevSamp(inner.to_string())
        } else if col.starts_with("var_samp(") && col.ends_with(")") {
            let inner = &col[9..col.len() - 1];
            AggregateColumn::VarSamp(inner.to_string())
        } else if col.starts_with("corr(") && col.ends_with(")") {
            let inner = &col[5..col.len() - 1];
            // expect two args separated by comma
            let parts: Vec<&str> = inner.split(',').map(|s| s.trim()).collect();
            if parts.len() == 2 {
                AggregateColumn::Corr(parts[0].to_string(), parts[1].to_string())
            } else {
                AggregateColumn::Regular(col.to_string())
            }
        } else {
            AggregateColumn::Regular(col.to_string())
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum PrepareResult {
    Success(Statement),
    UnrecognizedStatement,
}

struct TransactionState {
    active: bool,
    table_snapshots: HashMap<String, Vec<Row>>,
    schema_snapshot: HashMap<String, Vec<String>>,
    index_snapshot: HashMap<String, (String, Vec<String>)>,
    foreign_key_snapshot: HashMap<String, Vec<ForeignKey>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct ForeignKey {
    column: String,
    ref_table: String,
    ref_column: String,
}

impl TransactionState {
    fn inactive() -> Self {
        Self {
            active: false,
            table_snapshots: HashMap::new(),
            schema_snapshot: HashMap::new(),
            index_snapshot: HashMap::new(),
            foreign_key_snapshot: HashMap::new(),
        }
    }
}

struct SessionState {
    catalog: auth::AuthCatalog,
    current_user: Option<String>,
}

impl SessionState {
    fn new(catalog: auth::AuthCatalog) -> Self {
        Self {
            catalog,
            current_user: None,
        }
    }

    fn set_current_user(&mut self, username: String) {
        self.current_user = Some(username);
    }

    fn logout(&mut self) {
        self.current_user = None;
    }
}

#[allow(clippy::type_complexity)]
enum Statement {
    BeginTransaction,
    Login {
        username: String,
        password: String,
    },
    Logout,
    CreateUser {
        username: String,
        password: String,
        role: String,
    },
    AlterUser {
        username: String,
        password: Option<String>,
        role: Option<String>,
    },
    DropUser {
        username: String,
    },
    RenameUser {
        old_username: String,
        new_username: String,
    },
    Grant {
        username: String,
        privilege: String,
        table_name: String,
    },
    Revoke {
        username: String,
        privilege: String,
        table_name: String,
    },
    CommitTransaction,
    RollbackTransaction,
    Insert {
        table_name: Option<String>,
        values: Vec<String>,
    },
    Select {
        distinct: bool,
        columns: Option<Vec<String>>,
        from_table: Option<String>,       // Added for explicit table name
        join: Option<parser::JoinClause>, // Added for JOIN support
        group_by: Option<Vec<String>>,
        having: Option<(Vec<(String, String, String)>, Vec<String>)>,
        order_by: Option<(String, bool)>, // (column, is_asc)
        limit: Option<u32>,
        offset: Option<u32>,
    },
    SelectWhere {
        distinct: bool,
        columns: Option<Vec<String>>,
        from_table: Option<String>,
        join: Option<parser::JoinClause>,
        conditions: Vec<(String, String, String)>,
        operators: Vec<String>,
        group_by: Option<Vec<String>>,
        having: Option<(Vec<(String, String, String)>, Vec<String>)>,
        order_by: Option<(String, bool)>,
        limit: Option<u32>,
        offset: Option<u32>,
    },
    SelectWithCTE {
        cte_name: String,
        cte_query: String,
        distinct: bool,
        columns: Option<Vec<String>>,
        from_table: Option<String>,
        join: Option<parser::JoinClause>,
        group_by: Option<Vec<String>>,
        having: Option<(Vec<(String, String, String)>, Vec<String>)>,
        order_by: Option<(String, bool)>,
        limit: Option<u32>,
        offset: Option<u32>,
    },
    SelectWithCTEWhere {
        cte_name: String,
        cte_query: String,
        distinct: bool,
        columns: Option<Vec<String>>,
        from_table: Option<String>,
        join: Option<parser::JoinClause>,
        conditions: Vec<(String, String, String)>,
        operators: Vec<String>,
        group_by: Option<Vec<String>>,
        having: Option<(Vec<(String, String, String)>, Vec<String>)>,
        order_by: Option<(String, bool)>,
        limit: Option<u32>,
        offset: Option<u32>,
    },
    Update {
        table_name: Option<String>,
        id: u32,
        assignments: Vec<(String, String)>,
    },
    Union {
        sql1: String,
        sql2: String,
        all: bool,
    },
    InsertSelect {
        table_name: String,
        select_sql: String,
    },
    Delete {
        table_name: Option<String>,
        id: u32,
    },
    DeleteWhere {
        table_name: Option<String>,
        column: String,
        value: String,
    },
    DeleteAll,
    CreateTable {
        table_name: String,
        columns: Vec<String>,
        primary_key: Option<String>,
        unique_columns: Vec<String>,
        column_defaults: Vec<(String, String)>,
        not_null_columns: Vec<String>,
        column_types: Vec<(String, String)>,
        foreign_keys: Vec<(String, String, String)>,
    },
    AlterTableRename {
        table_name: String,
        new_name: String,
    },
    AlterTableAddColumn {
        table_name: String,
        column: String,
    },
    AlterTableDropColumn {
        table_name: String,
        column: String,
    },
    DropTable {
        table_name: String,
    },
    TruncateTable {
        table_name: String,
    },
    Export {
        path: String,
    },
    Import {
        path: String,
    },
    Restore {
        timestamp: u64,
    },
    Backup,
    CreateView {
        view_name: String,
        select_query: String,
    },
    DropView {
        view_name: String,
    },
    CreateIndex {
        index_name: String,
        table_name: String,
        column_names: Vec<String>,
    },
    DropIndex {
        index_name: String,
    },
    Analyze {
        table_name: String,
    },
    ShowStats {
        table_name: Option<String>,
    },
    Describe {
        table_name: String,
    },
    ShowTables,
    ShowIndexes,
    ShowIndexStats,
    ShowUsers,
    ShowGrants {
        username: Option<String>,
    },
}

fn print_prompt() {
    print!("db > ");
    if let Err(e) = io::stdout().flush() {
        eprintln!("Error flushing prompt: {}", e);
    }
}

// Compute ROW_NUMBER values for any encoded __row_number__ columns in the select list.
pub fn compute_row_number_map(
    rows: &Vec<&Row>,
    columns: &Option<Vec<String>>,
) -> std::collections::HashMap<String, std::collections::HashMap<u32, String>> {
    let mut result: std::collections::HashMap<String, std::collections::HashMap<u32, String>> =
        std::collections::HashMap::new();

    let cols: Vec<String> = match columns {
        Some(c) => c.clone(),
        None => Vec::new(),
    };

    // Find any window column expressions
    let window_cols: Vec<String> = cols
        .into_iter()
        .filter(|c| c.starts_with("__row_number__:"))
        .collect();
    if window_cols.is_empty() {
        return result;
    }

    for wc in window_cols {
        // parse encoded: __row_number__:partition_part\x1Forder_part
        let rest = wc.strip_prefix("__row_number__:").unwrap_or("");
        let parts: Vec<&str> = rest.split('\x1F').collect();
        let partition_part = parts.get(0).copied().unwrap_or("");
        let order_part = parts.get(1).copied().unwrap_or("");

        let partition_cols: Vec<String> = if partition_part.is_empty() {
            Vec::new()
        } else {
            partition_part.split(',').map(|s| s.to_string()).collect()
        };
        let order_specs: Vec<(String, bool)> = if order_part.is_empty() {
            Vec::new()
        } else {
            order_part
                .split(',')
                .map(|s| {
                    if s.ends_with(":DESC") {
                        (s[..s.len() - 5].to_string(), false)
                    } else {
                        (s.to_string(), true)
                    }
                })
                .collect()
        };

        // Group rows by partition key
        let mut groups: std::collections::HashMap<String, Vec<(&Row, usize)>> =
            std::collections::HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let mut key_parts: Vec<String> = Vec::new();
            for col in &partition_cols {
                key_parts.push(row.get_value(col).unwrap_or_else(|| "NULL".to_string()));
            }
            let key = key_parts.join("|");
            groups.entry(key).or_default().push((*row, idx));
        }

        let mut mapping: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        for (_k, mut group_rows) in groups.into_iter() {
            // sort group_rows according to order_specs
            group_rows.sort_by(|a, b| {
                let (ra, ia) = a;
                let (rb, ib) = b;
                for (col, asc) in &order_specs {
                    let va = ra.get_value(col).unwrap_or_default();
                    let vb = rb.get_value(col).unwrap_or_default();
                    // try numeric compare
                    if let (Ok(na), Ok(nb)) = (va.parse::<f64>(), vb.parse::<f64>()) {
                        if na < nb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if na > nb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    } else {
                        if va < vb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if va > vb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    }
                }
                // tie-breaker: original position
                ia.cmp(ib)
            });

            // assign row numbers starting at 1
            let mut rn: u32 = 1;
            for (row, _orig_idx) in group_rows {
                mapping.insert(row.id, rn.to_string());
                rn += 1;
            }
        }

        result.insert(wc, mapping);
    }

    result
}

// Compute RANK values for any encoded __rank__ columns in the select list.
pub fn compute_rank_map(
    rows: &Vec<&Row>,
    columns: &Option<Vec<String>>,
) -> std::collections::HashMap<String, std::collections::HashMap<u32, String>> {
    let mut result: std::collections::HashMap<String, std::collections::HashMap<u32, String>> =
        std::collections::HashMap::new();

    let cols: Vec<String> = match columns {
        Some(c) => c.clone(),
        None => Vec::new(),
    };

    // Find any window column expressions for rank
    let window_cols: Vec<String> = cols
        .into_iter()
        .filter(|c| c.starts_with("__rank__:"))
        .collect();
    if window_cols.is_empty() {
        return result;
    }

    for wc in window_cols {
        let rest = wc.strip_prefix("__rank__:").unwrap_or("");
        let parts: Vec<&str> = rest.split('\x1F').collect();
        let partition_part = parts.get(0).copied().unwrap_or("");
        let order_part = parts.get(1).copied().unwrap_or("");

        let partition_cols: Vec<String> = if partition_part.is_empty() {
            Vec::new()
        } else {
            partition_part.split(',').map(|s| s.to_string()).collect()
        };
        let order_specs: Vec<(String, bool)> = if order_part.is_empty() {
            Vec::new()
        } else {
            order_part
                .split(',')
                .map(|s| {
                    if s.ends_with(":DESC") {
                        (s[..s.len() - 5].to_string(), false)
                    } else {
                        (s.to_string(), true)
                    }
                })
                .collect()
        };

        // Group rows by partition key
        let mut groups: std::collections::HashMap<String, Vec<(&Row, usize)>> =
            std::collections::HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let mut key_parts: Vec<String> = Vec::new();
            for col in &partition_cols {
                key_parts.push(row.get_value(col).unwrap_or_else(|| "NULL".to_string()));
            }
            let key = key_parts.join("|");
            groups.entry(key).or_default().push((*row, idx));
        }

        let mut mapping: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        for (_k, mut group_rows) in groups.into_iter() {
            // sort group_rows according to order_specs
            group_rows.sort_by(|a, b| {
                let (ra, ia) = a;
                let (rb, ib) = b;
                for (col, asc) in &order_specs {
                    let va = ra.get_value(col).unwrap_or_default();
                    let vb = rb.get_value(col).unwrap_or_default();
                    // try numeric compare
                    if let (Ok(na), Ok(nb)) = (va.parse::<f64>(), vb.parse::<f64>()) {
                        if na < nb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if na > nb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    } else {
                        if va < vb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if va > vb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    }
                }
                // tie-breaker: original position
                ia.cmp(ib)
            });

            // assign ranks: ties receive same rank, next rank increases by count (RANK semantics)
            let mut prev_vals: Option<Vec<String>> = None;
            let mut prev_rank: u32 = 0;
            let mut idx_counter: u32 = 0;
            for (row, _orig_idx) in &group_rows {
                idx_counter += 1;
                let mut key_vals: Vec<String> = Vec::new();
                for (col, _) in &order_specs {
                    key_vals.push(row.get_value(col).unwrap_or_default());
                }
                if prev_vals.is_none() || prev_vals.as_ref().unwrap() != &key_vals {
                    // new value, rank equals current position (which accounts for previous ties)
                    prev_rank = idx_counter;
                    prev_vals = Some(key_vals);
                }
                mapping.insert(row.id, prev_rank.to_string());
            }
        }

        result.insert(wc, mapping);
    }

    result
}

// Compute DENSE_RANK values for any encoded __dense_rank__ columns in the select list.
pub fn compute_dense_rank_map(
    rows: &Vec<&Row>,
    columns: &Option<Vec<String>>,
) -> std::collections::HashMap<String, std::collections::HashMap<u32, String>> {
    let mut result: std::collections::HashMap<String, std::collections::HashMap<u32, String>> =
        std::collections::HashMap::new();

    let cols: Vec<String> = match columns {
        Some(c) => c.clone(),
        None => Vec::new(),
    };

    // Find any window column expressions for dense rank
    let window_cols: Vec<String> = cols
        .into_iter()
        .filter(|c| c.starts_with("__dense_rank__:"))
        .collect();
    if window_cols.is_empty() {
        return result;
    }

    for wc in window_cols {
        let rest = wc.strip_prefix("__dense_rank__:").unwrap_or("");
        let parts: Vec<&str> = rest.split('\x1F').collect();
        let partition_part = parts.get(0).copied().unwrap_or("");
        let order_part = parts.get(1).copied().unwrap_or("");

        let partition_cols: Vec<String> = if partition_part.is_empty() {
            Vec::new()
        } else {
            partition_part.split(',').map(|s| s.to_string()).collect()
        };
        let order_specs: Vec<(String, bool)> = if order_part.is_empty() {
            Vec::new()
        } else {
            order_part
                .split(',')
                .map(|s| {
                    if s.ends_with(":DESC") {
                        (s[..s.len() - 5].to_string(), false)
                    } else {
                        (s.to_string(), true)
                    }
                })
                .collect()
        };

        // Group rows by partition key
        let mut groups: std::collections::HashMap<String, Vec<(&Row, usize)>> =
            std::collections::HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let mut key_parts: Vec<String> = Vec::new();
            for col in &partition_cols {
                key_parts.push(row.get_value(col).unwrap_or_else(|| "NULL".to_string()));
            }
            let key = key_parts.join("|");
            groups.entry(key).or_default().push((*row, idx));
        }

        let mut mapping: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        for (_k, mut group_rows) in groups.into_iter() {
            // sort group_rows according to order_specs
            group_rows.sort_by(|a, b| {
                let (ra, ia) = a;
                let (rb, ib) = b;
                for (col, asc) in &order_specs {
                    let va = ra.get_value(col).unwrap_or_default();
                    let vb = rb.get_value(col).unwrap_or_default();
                    // try numeric compare
                    if let (Ok(na), Ok(nb)) = (va.parse::<f64>(), vb.parse::<f64>()) {
                        if na < nb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if na > nb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    } else {
                        if va < vb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if va > vb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    }
                }
                // tie-breaker: original position
                ia.cmp(ib)
            });

            // assign dense ranks: ties receive same rank, next rank increments by 1 (no gaps)
            let mut prev_vals: Option<Vec<String>> = None;
            let mut dense_rank: u32 = 0;
            for (row, _orig_idx) in &group_rows {
                let mut key_vals: Vec<String> = Vec::new();
                for (col, _) in &order_specs {
                    key_vals.push(row.get_value(col).unwrap_or_default());
                }
                if prev_vals.is_none() || prev_vals.as_ref().unwrap() != &key_vals {
                    dense_rank += 1;
                    prev_vals = Some(key_vals);
                }
                mapping.insert(row.id, dense_rank.to_string());
            }
        }

        result.insert(wc, mapping);
    }

    result
}

// Compute FIRST_VALUE values for any encoded __first_value__ columns in the select list.
// FIRST_VALUE(column) returns the value of `column` from the first row in the window.
pub fn compute_first_value_map(
    rows: &Vec<&Row>,
    columns: &Option<Vec<String>>,
) -> std::collections::HashMap<String, std::collections::HashMap<u32, String>> {
    let mut result: std::collections::HashMap<String, std::collections::HashMap<u32, String>> =
        std::collections::HashMap::new();

    let cols: Vec<String> = match columns {
        Some(c) => c.clone(),
        None => Vec::new(),
    };

    // Find any window column expressions for FIRST_VALUE
    let window_cols: Vec<String> = cols
        .into_iter()
        .filter(|c| c.starts_with("__first_value__:"))
        .collect();
    if window_cols.is_empty() {
        return result;
    }

    for wc in window_cols {
        // parse encoded: __first_value__:column\x1Fpartition_part\x1Ford_part
        let rest = wc.strip_prefix("__first_value__:").unwrap_or("");
        let parts: Vec<&str> = rest.split('\x1F').collect();
        let first_column = parts.get(0).copied().unwrap_or("");
        let partition_part = parts.get(1).copied().unwrap_or("");
        let order_part = parts.get(2).copied().unwrap_or("");

        let partition_cols: Vec<String> = if partition_part.is_empty() {
            Vec::new()
        } else {
            partition_part.split(',').map(|s| s.to_string()).collect()
        };
        let order_specs: Vec<(String, bool)> = if order_part.is_empty() {
            Vec::new()
        } else {
            order_part
                .split(',')
                .map(|s| {
                    if s.ends_with(":DESC") {
                        (s[..s.len() - 5].to_string(), false)
                    } else {
                        (s.to_string(), true)
                    }
                })
                .collect()
        };

        // Group rows by partition key
        let mut groups: std::collections::HashMap<String, Vec<(&Row, usize)>> =
            std::collections::HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let mut key_parts: Vec<String> = Vec::new();
            for col in &partition_cols {
                key_parts.push(row.get_value(col).unwrap_or_else(|| "NULL".to_string()));
            }
            let key = key_parts.join("|");
            groups.entry(key).or_default().push((*row, idx));
        }

        let mut mapping: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        for (_k, mut group_rows) in groups.into_iter() {
            // sort group_rows according to order_specs
            group_rows.sort_by(|a, b| {
                let (ra, ia) = a;
                let (rb, ib) = b;
                for (col, asc) in &order_specs {
                    let va = ra.get_value(col).unwrap_or_default();
                    let vb = rb.get_value(col).unwrap_or_default();
                    // try numeric compare
                    if let (Ok(na), Ok(nb)) = (va.parse::<f64>(), vb.parse::<f64>()) {
                        if na < nb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if na > nb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    } else {
                        if va < vb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if va > vb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    }
                }
                // tie-breaker: original position
                ia.cmp(ib)
            });

            // Determine the first value for the group (if any)
            let first_val = if group_rows.is_empty() {
                "NULL".to_string()
            } else {
                group_rows[0]
                    .0
                    .get_value(&first_column.to_string())
                    .unwrap_or_else(|| "NULL".to_string())
            };

            for (row, _orig_idx) in &group_rows {
                mapping.insert(row.id, first_val.clone());
            }
        }

        result.insert(wc, mapping);
    }

    result
}

// Compute LAST_VALUE values for any encoded __last_value__ columns in the select list.
// LAST_VALUE(column) returns the value of `column` from the last row in the window.
pub fn compute_last_value_map(
    rows: &Vec<&Row>,
    columns: &Option<Vec<String>>,
) -> std::collections::HashMap<String, std::collections::HashMap<u32, String>> {
    let mut result: std::collections::HashMap<String, std::collections::HashMap<u32, String>> =
        std::collections::HashMap::new();

    let cols: Vec<String> = match columns {
        Some(c) => c.clone(),
        None => Vec::new(),
    };

    // Find any window column expressions for LAST_VALUE
    let window_cols: Vec<String> = cols
        .into_iter()
        .filter(|c| c.starts_with("__last_value__:"))
        .collect();
    if window_cols.is_empty() {
        return result;
    }

    for wc in window_cols {
        // parse encoded: __last_value__:column\x1Fpartition_part\x1Ford_part
        let rest = wc.strip_prefix("__last_value__:").unwrap_or("");
        let parts: Vec<&str> = rest.split('\x1F').collect();
        let last_column = parts.get(0).copied().unwrap_or("");
        let partition_part = parts.get(1).copied().unwrap_or("");
        let order_part = parts.get(2).copied().unwrap_or("");

        let partition_cols: Vec<String> = if partition_part.is_empty() {
            Vec::new()
        } else {
            partition_part.split(',').map(|s| s.to_string()).collect()
        };
        let order_specs: Vec<(String, bool)> = if order_part.is_empty() {
            Vec::new()
        } else {
            order_part
                .split(',')
                .map(|s| {
                    if s.ends_with(":DESC") {
                        (s[..s.len() - 5].to_string(), false)
                    } else {
                        (s.to_string(), true)
                    }
                })
                .collect()
        };

        // Group rows by partition key
        let mut groups: std::collections::HashMap<String, Vec<(&Row, usize)>> =
            std::collections::HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let mut key_parts: Vec<String> = Vec::new();
            for col in &partition_cols {
                key_parts.push(row.get_value(col).unwrap_or_else(|| "NULL".to_string()));
            }
            let key = key_parts.join("|");
            groups.entry(key).or_default().push((*row, idx));
        }

        let mut mapping: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        for (_k, mut group_rows) in groups.into_iter() {
            // sort group_rows according to order_specs
            group_rows.sort_by(|a, b| {
                let (ra, ia) = a;
                let (rb, ib) = b;
                for (col, asc) in &order_specs {
                    let va = ra.get_value(col).unwrap_or_default();
                    let vb = rb.get_value(col).unwrap_or_default();
                    // try numeric compare
                    if let (Ok(na), Ok(nb)) = (va.parse::<f64>(), vb.parse::<f64>()) {
                        if na < nb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if na > nb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    } else {
                        if va < vb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if va > vb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    }
                }
                // tie-breaker: original position
                ia.cmp(ib)
            });

            // Determine the last value for the group (if any)
            let last_val = if group_rows.is_empty() {
                "NULL".to_string()
            } else {
                let last_idx = group_rows.len() - 1;
                group_rows[last_idx]
                    .0
                    .get_value(&last_column.to_string())
                    .unwrap_or_else(|| "NULL".to_string())
            };

            for (row, _orig_idx) in &group_rows {
                mapping.insert(row.id, last_val.clone());
            }
        }

        result.insert(wc, mapping);
    }

    result
}

// Compute LEAD values for any encoded __lead__ columns in the select list.
// LEAD(column, offset, default) returns the value of column from offset rows ahead in the window.
pub fn compute_lead_map(
    rows: &Vec<&Row>,
    columns: &Option<Vec<String>>,
) -> std::collections::HashMap<String, std::collections::HashMap<u32, String>> {
    let mut result: std::collections::HashMap<String, std::collections::HashMap<u32, String>> =
        std::collections::HashMap::new();

    let cols: Vec<String> = match columns {
        Some(c) => c.clone(),
        None => Vec::new(),
    };

    // Find any window column expressions for LEAD
    let window_cols: Vec<String> = cols
        .into_iter()
        .filter(|c| c.starts_with("__lead__:"))
        .collect();
    if window_cols.is_empty() {
        return result;
    }

    for wc in window_cols {
        // parse encoded: __lead__:column\x1Foffset\x1Fdefault\x1Fpartition_part\x1Forder_part
        let rest = wc.strip_prefix("__lead__:").unwrap_or("");
        let parts: Vec<&str> = rest.split('\x1F').collect();
        if parts.len() < 5 {
            continue; // Invalid format
        }

        let lead_column = parts[0].to_string();
        let offset: usize = parts[1].parse().unwrap_or(1);
        let default_value = parts[2].to_string();
        let partition_part = parts[3];
        let order_part = parts[4];

        let partition_cols: Vec<String> = if partition_part.is_empty() {
            Vec::new()
        } else {
            partition_part.split(',').map(|s| s.to_string()).collect()
        };
        let order_specs: Vec<(String, bool)> = if order_part.is_empty() {
            Vec::new()
        } else {
            order_part
                .split(',')
                .map(|s| {
                    if s.ends_with(":DESC") {
                        (s[..s.len() - 5].to_string(), false)
                    } else {
                        (s.to_string(), true)
                    }
                })
                .collect()
        };

        // Group rows by partition key
        let mut groups: std::collections::HashMap<String, Vec<(&Row, usize)>> =
            std::collections::HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let mut key_parts: Vec<String> = Vec::new();
            for col in &partition_cols {
                key_parts.push(row.get_value(col).unwrap_or_else(|| "NULL".to_string()));
            }
            let key = key_parts.join("|");
            groups.entry(key).or_default().push((*row, idx));
        }

        let mut mapping: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        for (_k, mut group_rows) in groups.into_iter() {
            // sort group_rows according to order_specs
            group_rows.sort_by(|a, b| {
                let (ra, ia) = a;
                let (rb, ib) = b;
                for (col, asc) in &order_specs {
                    let va = ra.get_value(col).unwrap_or_default();
                    let vb = rb.get_value(col).unwrap_or_default();
                    // try numeric compare
                    if let (Ok(na), Ok(nb)) = (va.parse::<f64>(), vb.parse::<f64>()) {
                        if na < nb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if na > nb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    } else {
                        if va < vb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if va > vb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    }
                }
                // tie-breaker: original position
                ia.cmp(ib)
            });

            // Compute LEAD values: for each row, get the value from offset rows ahead
            for (current_idx, (row, _orig_idx)) in group_rows.iter().enumerate() {
                let lead_idx = current_idx + offset;
                let lead_value = if lead_idx < group_rows.len() {
                    // Get the lead row's column value
                    group_rows[lead_idx]
                        .0
                        .get_value(&lead_column)
                        .unwrap_or_else(|| default_value.clone())
                } else {
                    // Out of bounds, use default
                    default_value.clone()
                };
                mapping.insert(row.id, lead_value);
            }
        }

        result.insert(wc, mapping);
    }

    result
}

// Compute LAG values for any encoded __lag__ columns in the select list.
// LAG(column, offset, default) returns the value of column from offset rows behind in the window.
pub fn compute_lag_map(
    rows: &Vec<&Row>,
    columns: &Option<Vec<String>>,
) -> std::collections::HashMap<String, std::collections::HashMap<u32, String>> {
    let mut result: std::collections::HashMap<String, std::collections::HashMap<u32, String>> =
        std::collections::HashMap::new();

    let cols: Vec<String> = match columns {
        Some(c) => c.clone(),
        None => Vec::new(),
    };

    // Find any window column expressions for LAG
    let window_cols: Vec<String> = cols
        .into_iter()
        .filter(|c| c.starts_with("__lag__:"))
        .collect();
    if window_cols.is_empty() {
        return result;
    }

    for wc in window_cols {
        // parse encoded: __lag__:column\x1Foffset\x1Fdefault\x1Fpartition_part\x1Forder_part
        let rest = wc.strip_prefix("__lag__:").unwrap_or("");
        let parts: Vec<&str> = rest.split('\x1F').collect();
        if parts.len() < 5 {
            continue; // Invalid format
        }

        let lag_column = parts[0].to_string();
        let offset: usize = parts[1].parse().unwrap_or(1);
        let default_value = parts[2].to_string();
        let partition_part = parts[3];
        let order_part = parts[4];

        let partition_cols: Vec<String> = if partition_part.is_empty() {
            Vec::new()
        } else {
            partition_part.split(',').map(|s| s.to_string()).collect()
        };
        let order_specs: Vec<(String, bool)> = if order_part.is_empty() {
            Vec::new()
        } else {
            order_part
                .split(',')
                .map(|s| {
                    if s.ends_with(":DESC") {
                        (s[..s.len() - 5].to_string(), false)
                    } else {
                        (s.to_string(), true)
                    }
                })
                .collect()
        };

        // Group rows by partition key
        let mut groups: std::collections::HashMap<String, Vec<(&Row, usize)>> =
            std::collections::HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let mut key_parts: Vec<String> = Vec::new();
            for col in &partition_cols {
                key_parts.push(row.get_value(col).unwrap_or_else(|| "NULL".to_string()));
            }
            let key = key_parts.join("|");
            groups.entry(key).or_default().push((*row, idx));
        }

        let mut mapping: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        for (_k, mut group_rows) in groups.into_iter() {
            // sort group_rows according to order_specs
            group_rows.sort_by(|a, b| {
                let (ra, ia) = a;
                let (rb, ib) = b;
                for (col, asc) in &order_specs {
                    let va = ra.get_value(col).unwrap_or_default();
                    let vb = rb.get_value(col).unwrap_or_default();
                    // try numeric compare
                    if let (Ok(na), Ok(nb)) = (va.parse::<f64>(), vb.parse::<f64>()) {
                        if na < nb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if na > nb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    } else {
                        if va < vb {
                            return if *asc {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            };
                        }
                        if va > vb {
                            return if *asc {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            };
                        }
                    }
                }
                // tie-breaker: original position
                ia.cmp(ib)
            });

            // Compute LAG values: for each row, get the value from offset rows behind
            for (current_idx, (row, _orig_idx)) in group_rows.iter().enumerate() {
                let lag_value = if current_idx >= offset {
                    // Get the lag row's column value
                    group_rows[current_idx - offset]
                        .0
                        .get_value(&lag_column)
                        .unwrap_or_else(|| default_value.clone())
                } else {
                    // Out of bounds, use default
                    default_value.clone()
                };
                mapping.insert(row.id, lag_value);
            }
        }

        result.insert(wc, mapping);
    }

    result
}

fn handle_session_statement(statement: &Statement, session: &mut SessionState) -> bool {
    match statement {
        Statement::Export { .. }
        | Statement::Import { .. }
        | Statement::Restore { .. }
        | Statement::Backup => {
            let is_admin = session
                .current_user
                .as_deref()
                .map(|user| {
                    session
                        .catalog
                        .accounts
                        .get(user)
                        .map(|account| account.role == "admin")
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !is_admin {
                println!("Error: Administrator login required");
                return true;
            }
            // Handled by execute_statement; continue normal dispatch.
            false
        }
        Statement::Login { username, password } => {
            eprintln!("DEBUG handle_session: Login - username: {}", username);
            if session.catalog.verify_password(username, password) {
                session.set_current_user(username.clone());
                println!("Logged in as {}", username);
            } else {
                println!("Login failed: invalid username or password");
            }
            true
        }
        Statement::Logout => {
            let user = session.current_user.clone();
            if let Some(username) = user {
                session.logout();
                println!("Logged out user {}", username);
            } else {
                println!("No user is currently logged in.");
            }
            true
        }
        Statement::CreateUser {
            username,
            password,
            role,
        } => {
            let is_admin = session
                .current_user
                .as_deref()
                .map(|user| {
                    session
                        .catalog
                        .accounts
                        .get(user)
                        .map(|account| account.role == "admin")
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !session.catalog.accounts.is_empty() && !is_admin {
                println!("Error: Administrator login required");
                return true;
            }
            match session.catalog.create_account(username, password, role) {
                Ok(()) => match session.catalog.save("auth.json") {
                    Ok(()) => println!("User '{}' created.", username),
                    Err(error) => println!("Error saving authorization catalog: {}", error),
                },
                Err(error) => println!("Error: {}", error),
            }
            true
        }
        Statement::AlterUser {
            username,
            password,
            role,
        } => {
            let is_admin = session
                .current_user
                .as_deref()
                .map(|user| {
                    session
                        .catalog
                        .accounts
                        .get(user)
                        .map(|account| account.role == "admin")
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !is_admin {
                println!("Error: Administrator login required");
                return true;
            }
            match session
                .catalog
                .alter_account(username, password.as_deref(), role.as_deref())
            {
                Ok(()) => match session.catalog.save("auth.json") {
                    Ok(()) => println!("User '{}' altered.", username),
                    Err(error) => println!("Error saving authorization catalog: {}", error),
                },
                Err(error) => println!("Error: {}", error),
            }
            true
        }
        Statement::DropUser { username } => {
            let is_admin = session
                .current_user
                .as_deref()
                .map(|user| {
                    session
                        .catalog
                        .accounts
                        .get(user)
                        .map(|account| account.role == "admin")
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !is_admin {
                println!("Error: Administrator login required");
                return true;
            }
            match session.catalog.drop_account(username) {
                Ok(()) => match session.catalog.save("auth.json") {
                    Ok(()) => println!("User '{}' dropped.", username),
                    Err(error) => println!("Error saving authorization catalog: {}", error),
                },
                Err(error) => println!("Error: {}", error),
            }
            true
        }
        Statement::RenameUser {
            old_username,
            new_username,
        } => {
            let is_admin = session
                .current_user
                .as_deref()
                .map(|user| {
                    session
                        .catalog
                        .accounts
                        .get(user)
                        .map(|account| account.role == "admin")
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !is_admin {
                println!("Error: Administrator login required");
                return true;
            }
            match session.catalog.rename_account(old_username, new_username) {
                Ok(()) => match session.catalog.save("auth.json") {
                    Ok(()) => println!("User '{}' renamed to '{}'.", old_username, new_username),
                    Err(error) => println!("Error saving authorization catalog: {}", error),
                },
                Err(error) => println!("Error: {}", error),
            }
            true
        }
        Statement::Grant {
            username,
            privilege,
            table_name,
        } => {
            let is_admin = session
                .current_user
                .as_deref()
                .map(|user| {
                    session
                        .catalog
                        .accounts
                        .get(user)
                        .map(|account| account.role == "admin")
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !is_admin {
                println!("Error: Administrator login required");
                return true;
            }
            match session.catalog.grant(username, privilege, table_name) {
                Ok(()) => match session.catalog.save("auth.json") {
                    Ok(()) => println!(
                        "Granted '{}' on table '{}' to user '{}'.",
                        privilege, table_name, username
                    ),
                    Err(error) => println!("Error saving authorization catalog: {}", error),
                },
                Err(error) => println!("Error: {}", error),
            }
            true
        }
        Statement::Revoke {
            username,
            privilege,
            table_name,
        } => {
            let is_admin = session
                .current_user
                .as_deref()
                .map(|user| {
                    session
                        .catalog
                        .accounts
                        .get(user)
                        .map(|account| account.role == "admin")
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !is_admin {
                println!("Error: Administrator login required");
                return true;
            }
            if session.catalog.revoke(username, privilege, table_name) {
                match session.catalog.save("auth.json") {
                    Ok(()) => println!(
                        "Revoked '{}' on table '{}' from user '{}'.",
                        privilege, table_name, username
                    ),
                    Err(error) => println!("Error saving authorization catalog: {}", error),
                }
            } else {
                println!(
                    "Error: No matching grant for user '{}' on privilege '{}' for table '{}'",
                    username, privilege, table_name
                );
            }
            true
        }
        _ => false,
    }
}

fn statement_permission(statement: &Statement) -> Option<(&'static str, String)> {
    match statement {
        Statement::Select { from_table, .. }
        | Statement::SelectWhere { from_table, .. }
        | Statement::SelectWithCTE { from_table, .. }
        | Statement::SelectWithCTEWhere { from_table, .. } => Some((
            "select",
            from_table.as_deref().unwrap_or("users").to_lowercase(),
        )),
        Statement::Insert { table_name, .. } => Some((
            "insert",
            table_name.as_deref().unwrap_or("users").to_lowercase(),
        )),
        Statement::InsertSelect { table_name, .. } => Some(("insert", table_name.to_lowercase())),
        Statement::Update { table_name, .. } => Some((
            "update",
            table_name.as_deref().unwrap_or("users").to_lowercase(),
        )),
        Statement::Delete { table_name, .. } | Statement::DeleteWhere { table_name, .. } => Some((
            "delete",
            table_name.as_deref().unwrap_or("users").to_lowercase(),
        )),
        Statement::DeleteAll => Some(("delete", "users".to_string())),
        Statement::CreateTable { table_name, .. }
        | Statement::DropTable { table_name }
        | Statement::TruncateTable { table_name } => Some(("ddl", table_name.to_lowercase())),
        Statement::AlterTableRename { table_name, .. }
        | Statement::AlterTableAddColumn { table_name, .. }
        | Statement::AlterTableDropColumn { table_name, .. } => {
            Some(("ddl", table_name.to_lowercase()))
        }
        Statement::CreateView { view_name, .. } => Some(("ddl", view_name.to_lowercase())),
        Statement::DropView { view_name } => Some(("ddl", view_name.to_lowercase())),
        Statement::CreateIndex { table_name, .. } => Some(("ddl", table_name.to_lowercase())),
        Statement::Describe { table_name } => Some(("select", table_name.to_lowercase())),
        Statement::DropIndex { .. }
        | Statement::Analyze { .. }
        | Statement::ShowStats { .. }
        | Statement::ShowTables
        | Statement::ShowIndexes
        | Statement::ShowIndexStats
        | Statement::ShowUsers
        | Statement::ShowGrants { .. }
        | Statement::BeginTransaction
        | Statement::CommitTransaction
        | Statement::RollbackTransaction
        | Statement::Login { .. }
        | Statement::Logout
        | Statement::CreateUser { .. }
        | Statement::AlterUser { .. }
        | Statement::DropUser { .. }
        | Statement::RenameUser { .. }
        | Statement::Grant { .. }
        | Statement::Revoke { .. }
        | Statement::Union { .. }
        | Statement::Export { .. }
        | Statement::Import { .. }
        | Statement::Restore { .. }
        | Statement::Backup => None,
    }
}

fn persistence_write_target(statement: &Statement) -> Option<(&'static str, String)> {
    match statement {
        Statement::Insert { table_name, .. } => Some((
            "INSERT",
            table_name.as_deref().unwrap_or("users").to_lowercase(),
        )),
        Statement::InsertSelect { table_name, .. } => Some(("INSERT", table_name.to_lowercase())),
        Statement::Update { table_name, .. } => Some((
            "UPDATE",
            table_name.as_deref().unwrap_or("users").to_lowercase(),
        )),
        Statement::Delete { table_name, .. } | Statement::DeleteWhere { table_name, .. } => Some((
            "DELETE",
            table_name.as_deref().unwrap_or("users").to_lowercase(),
        )),
        Statement::DeleteAll => Some(("DELETE", "users".to_string())),
        Statement::CreateTable { table_name, .. } => {
            Some(("CREATE TABLE", table_name.to_lowercase()))
        }
        Statement::DropTable { table_name } => Some(("DROP TABLE", table_name.to_lowercase())),
        Statement::TruncateTable { table_name } => {
            Some(("TRUNCATE TABLE", table_name.to_lowercase()))
        }
        _ => None,
    }
}

fn audit_target(statement: &Statement) -> (&'static str, Option<String>) {
    match statement {
        Statement::BeginTransaction => ("BEGIN", None),
        Statement::CommitTransaction => ("COMMIT", None),
        Statement::RollbackTransaction => ("ROLLBACK", None),
        Statement::Login { .. } => ("LOGIN", None),
        Statement::Logout => ("LOGOUT", None),
        Statement::CreateUser { .. } => ("CREATE USER", None),
        Statement::AlterUser { .. } => ("ALTER USER", None),
        Statement::DropUser { .. } => ("DROP USER", None),
        Statement::RenameUser { .. } => ("RENAME USER", None),
        Statement::Grant { table_name, .. } => ("GRANT", Some(table_name.to_lowercase())),
        Statement::Revoke { table_name, .. } => ("REVOKE", Some(table_name.to_lowercase())),
        Statement::Insert { table_name, .. } => (
            "INSERT",
            Some(table_name.as_deref().unwrap_or("users").to_lowercase()),
        ),
        Statement::InsertSelect { table_name, .. } => {
            ("INSERT SELECT", Some(table_name.to_lowercase()))
        }
        Statement::Update { table_name, .. } => (
            "UPDATE",
            Some(table_name.as_deref().unwrap_or("users").to_lowercase()),
        ),
        Statement::Delete { table_name, .. } | Statement::DeleteWhere { table_name, .. } => (
            "DELETE",
            Some(table_name.as_deref().unwrap_or("users").to_lowercase()),
        ),
        Statement::DeleteAll => ("DELETE", Some("users".to_string())),
        Statement::CreateTable { table_name, .. } => {
            ("CREATE TABLE", Some(table_name.to_lowercase()))
        }
        Statement::AlterTableRename { table_name, .. } => {
            ("ALTER TABLE RENAME", Some(table_name.to_lowercase()))
        }
        Statement::AlterTableAddColumn { table_name, .. } => {
            ("ALTER TABLE ADD COLUMN", Some(table_name.to_lowercase()))
        }
        Statement::AlterTableDropColumn { table_name, .. } => {
            ("ALTER TABLE DROP COLUMN", Some(table_name.to_lowercase()))
        }
        Statement::DropTable { table_name } => ("DROP TABLE", Some(table_name.to_lowercase())),
        Statement::TruncateTable { table_name } => {
            ("TRUNCATE TABLE", Some(table_name.to_lowercase()))
        }
        Statement::CreateView { view_name, .. } => ("CREATE VIEW", Some(view_name.to_lowercase())),
        Statement::DropView { view_name } => ("DROP VIEW", Some(view_name.to_lowercase())),
        Statement::Export { .. } => ("EXPORT", None),
        Statement::Import { .. } => ("IMPORT", None),
        Statement::Restore { .. } => ("RESTORE", None),
        Statement::Backup => ("BACKUP", None),
        Statement::CreateIndex { table_name, .. } => {
            ("CREATE INDEX", Some(table_name.to_lowercase()))
        }
        Statement::DropIndex { index_name } => ("DROP INDEX", Some(index_name.to_lowercase())),
        Statement::Analyze { table_name } => ("ANALYZE", Some(table_name.to_lowercase())),
        Statement::ShowStats { table_name } => (
            "SHOW STATS",
            table_name.as_ref().map(|name| name.to_lowercase()),
        ),
        Statement::Describe { table_name } => ("DESCRIBE", Some(table_name.to_lowercase())),
        Statement::ShowTables => ("SHOW TABLES", None),
        Statement::ShowIndexes => ("SHOW INDEXES", None),
        Statement::ShowIndexStats => ("SHOW INDEX STATS", None),
        Statement::ShowUsers => ("SHOW USERS", None),
        Statement::ShowGrants { .. } => ("SHOW GRANTS", None),
        Statement::Select { from_table, .. }
        | Statement::SelectWhere { from_table, .. }
        | Statement::SelectWithCTE { from_table, .. }
        | Statement::SelectWithCTEWhere { from_table, .. } => (
            "SELECT",
            from_table.as_ref().map(|name| name.to_lowercase()),
        ),
        Statement::Union { .. } => ("UNION", None),
    }
}

fn backup_file_for(table_name: &str) -> String {
    match table_name.to_lowercase().as_str() {
        "users" => "data.json".to_string(),
        "orders" => "orders.json".to_string(),
        other => format!("{}.json", other),
    }
}

fn collect_backup_files(tables: &HashMap<String, Table>) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for table_name in tables.keys() {
        let filename = backup_file_for(table_name);
        if let Ok(data) = std::fs::read(&filename) {
            files.push((filename, data));
        }
    }
    for filename in [
        "schemas.json",
        "defaults.json",
        "notnull.json",
        "types.json",
        "metadata.json",
        "auth.json",
        "indexes.json",
        "foreign_keys.json",
    ] {
        if let Ok(data) = std::fs::read(filename) {
            files.push((filename.to_string(), data));
        }
    }
    files
}

thread_local! {
    // Per-session count of SELECTs that matched each index (not persisted).
    static INDEX_USAGE: std::cell::RefCell<HashMap<String, u64>> = std::cell::RefCell::new(HashMap::new());
}

fn record_index_use(index_name: &str) {
    INDEX_USAGE.with(|u| *u.borrow_mut().entry(index_name.to_string()).or_insert(0) += 1);
}

fn index_use_count(index_name: &str) -> u64 {
    INDEX_USAGE.with(|u| u.borrow().get(index_name).copied().unwrap_or(0))
}

fn clear_index_use(index_name: &str) {
    INDEX_USAGE.with(|u| {
        u.borrow_mut().remove(index_name);
    });
}

fn list_users_for_admin(session: &SessionState) -> Option<Vec<(String, String)>> {
    let username = session.current_user.as_deref()?.trim().to_lowercase();
    let account = session.catalog.accounts.get(&username)?;
    if account.role != "admin" {
        return None;
    }

    let mut users: Vec<(String, String)> = session
        .catalog
        .accounts
        .values()
        .map(|account| (account.username.clone(), account.role.clone()))
        .collect();
    users.sort_by(|left, right| left.0.cmp(&right.0));
    Some(users)
}

fn visible_grants_for_session(
    session: &SessionState,
    requested_username: Option<&str>,
) -> Result<(String, Vec<(String, String)>), String> {
    let current_username = session
        .current_user
        .as_deref()
        .map(|username| username.trim().to_ascii_lowercase())
        .filter(|username| !username.is_empty())
        .ok_or_else(|| "Login required".to_string())?;
    let current_account = session
        .catalog
        .accounts
        .get(&current_username)
        .ok_or_else(|| "Login required".to_string())?;

    let target_username = match requested_username {
        Some(username) if current_account.role == "admin" => username.trim().to_ascii_lowercase(),
        Some(_) => return Err("Administrator login required to inspect another user".to_string()),
        None => current_username,
    };
    if !session.catalog.accounts.contains_key(&target_username) {
        return Err(format!("User '{}' does not exist", target_username));
    }

    let mut grants: Vec<(String, String)> = session
        .catalog
        .grants
        .iter()
        .filter(|grant| grant.username == target_username)
        .map(|grant| (grant.privilege.clone(), grant.table_name.clone()))
        .collect();
    grants.sort();
    Ok((target_username, grants))
}

fn execute_authorized_statement(
    statement: Statement,
    session: &SessionState,
    tables: &mut HashMap<String, Table>,
    schemas: &mut HashMap<String, Vec<String>>,
    views: &mut HashMap<String, String>,
    constraints: &mut HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    >,
    indexes: &mut HashMap<String, (String, Vec<String>)>,
    tx: &mut TransactionState,
    database_manager: &mut DatabaseManager,
    session_id: &str,
) {
    let (audit_operation, audit_table) = audit_target(&statement);
    let audit_user = session.current_user.as_deref().unwrap_or("anonymous");
    if !session.catalog.accounts.is_empty() {
        let Some(username) = session.current_user.as_deref() else {
            println!("Error: Login required");
            let _ = database_manager.log_audit(
                "anonymous",
                session_id,
                audit_operation,
                audit_table.as_deref(),
                false,
                Some("login required"),
            );
            return;
        };

        if let Some((privilege, table_name)) = statement_permission(&statement) {
            if !session.catalog.has_grant(username, privilege, &table_name)
                && !session.catalog.has_grant(username, "all", &table_name)
            {
                println!(
                    "Error: User '{}' lacks {} permission on table '{}'",
                    username, privilege, table_name
                );
                let _ = database_manager.log_audit(
                    username,
                    session_id,
                    audit_operation,
                    Some(&table_name),
                    false,
                    Some("permission denied"),
                );
                return;
            }
        }
    }

    if let Statement::ShowUsers = &statement {
        let users = list_users_for_admin(session);
        if let Some(users) = &users {
            if users.is_empty() {
                println!("No users found.");
            } else {
                println!("Users:");
                for (username, role) in users {
                    println!("  {} ({})", username, role);
                }
            }
        } else {
            println!("Error: Administrator login required");
        }
        let _ = database_manager.log_audit(
            audit_user,
            session_id,
            audit_operation,
            audit_table.as_deref(),
            users.is_some(),
            users.is_none().then_some("administrator login required"),
        );
        return;
    }

    if let Statement::Backup = &statement {
        let result = backup_database_now(session, tables, tx, database_manager);
        match &result {
            Ok(backup_id) => println!("Backup created: {}", backup_id),
            Err(error) => println!("Error: {}", error),
        }
        let _ = database_manager.log_audit(
            audit_user,
            session_id,
            audit_operation,
            audit_table.as_deref(),
            result.is_ok(),
            result.as_ref().err().map(String::as_str),
        );
        return;
    }

    if let Statement::Restore { timestamp } = &statement {
        let result = restore_database_to(
            *timestamp,
            session,
            tables,
            schemas,
            constraints,
            tx,
            database_manager,
        );
        match &result {
            Ok(backup_id) => println!(
                "Database restored from backup '{}' (target time {})",
                backup_id, timestamp
            ),
            Err(error) => println!("Error: {}", error),
        }
        let _ = database_manager.log_audit(
            audit_user,
            session_id,
            audit_operation,
            audit_table.as_deref(),
            result.is_ok(),
            result.as_ref().err().map(String::as_str),
        );
        return;
    }

    if let Statement::ShowGrants { username } = &statement {
        let result = visible_grants_for_session(session, username.as_deref());
        match &result {
            Ok((target_username, grants)) if grants.is_empty() => {
                println!("No grants found for user '{}'.", target_username);
            }
            Ok((target_username, grants)) => {
                println!("Grants for '{}':", target_username);
                for (privilege, table_name) in grants {
                    println!("  {} ON {}", privilege, table_name);
                }
            }
            Err(error) => println!("Error: {}", error),
        }
        let _ = database_manager.log_audit(
            audit_user,
            session_id,
            audit_operation,
            audit_table.as_deref(),
            result.is_ok(),
            result.as_ref().err().map(String::as_str),
        );
        return;
    }

    let write_target = persistence_write_target(&statement);
    let transaction_was_active = tx.active;
    let mut row_lock_acquired = false;
    let row_locks = match &statement {
        Statement::Update { table_name, id, .. } => {
            vec![(
                table_name.as_deref().unwrap_or("users").to_string(),
                vec![*id],
            )]
        }
        Statement::Delete { table_name, id } => {
            vec![(
                table_name.as_deref().unwrap_or("users").to_string(),
                vec![*id],
            )]
        }
        Statement::DeleteWhere {
            table_name,
            column,
            value,
        } => {
            let name = table_name.as_deref().unwrap_or("users").to_lowercase();
            let ids = tables
                .get(&name)
                .and_then(|table| table.select_where(column, "=", value).ok())
                .map(|rows| rows.into_iter().map(|row| row.id).collect())
                .unwrap_or_default();
            vec![(name, ids)]
        }
        Statement::DeleteAll => {
            let ids = tables
                .get("users")
                .map(|table| table.select_all().into_iter().map(|row| row.id).collect())
                .unwrap_or_default();
            vec![("users".to_string(), ids)]
        }
        _ => Vec::new(),
    };
    // Clean up any expired locks before acquiring new ones to prevent stale locks from blocking
    let _cleaned_count = database_manager.cleanup_expired_locks();

    for (table_name, row_ids) in &row_locks {
        if let Err(error) = database_manager.lock_rows(table_name, row_ids, session_id) {
            println!("Error: {}", error);
            let _ = database_manager.log_audit(
                audit_user,
                session_id,
                audit_operation,
                audit_table.as_deref(),
                false,
                Some("row lock denied"),
            );
            return;
        }
        row_lock_acquired |= !row_ids.is_empty();
    }
    match &statement {
        Statement::BeginTransaction if !transaction_was_active => {
            if let Err(error) = database_manager.log_transaction_begin(session_id) {
                println!("Error writing transaction WAL entry: {}", error);
                return;
            }
            let schema_before = std::fs::read_to_string(SCHEMA_FILE).ok();
            if let Err(error) = database_manager.log_schema_image(session_id, schema_before) {
                println!("Error writing transaction WAL entry: {}", error);
                return;
            }
        }
        _ => {}
    }
    if let Some((operation, table_name)) = &write_target {
        if transaction_was_active && !database_manager.table_imaged_in_tx(table_name) {
            let before = std::fs::read_to_string(table_file_for(table_name)).ok();
            if let Err(error) = database_manager.log_table_image(session_id, table_name, before) {
                println!("Error writing durability log: {}", error);
                let _ = database_manager.log_audit(
                    audit_user,
                    session_id,
                    audit_operation,
                    audit_table.as_deref(),
                    false,
                    Some("WAL write failed"),
                );
                return;
            }
        }
        if let Err(error) = database_manager.log_write_before(table_name, operation) {
            println!("Error writing durability log: {}", error);
            let _ = database_manager.log_audit(
                audit_user,
                session_id,
                audit_operation,
                audit_table.as_deref(),
                false,
                Some("WAL write failed"),
            );
            return;
        }
    }

    execute_statement(statement, tables, schemas, views, constraints, indexes, tx);
    if row_lock_acquired && !transaction_was_active {
        for (table_name, row_ids) in &row_locks {
            for row_id in row_ids {
                let _ = database_manager.unlock_row(table_name, *row_id, session_id);
            }
        }
    }
    if transaction_was_active {
        match audit_operation {
            "COMMIT" => {
                if let Err(error) = database_manager.log_transaction_commit(session_id) {
                    println!("Error writing transaction WAL entry: {}", error);
                }
            }
            "ROLLBACK" => {
                if let Err(error) = database_manager.log_transaction_rollback(session_id) {
                    println!("Error writing transaction WAL entry: {}", error);
                }
            }
            _ => {}
        }
        if matches!(audit_operation, "COMMIT" | "ROLLBACK") {
            database_manager.release_row_locks(session_id);
        }
    }
    let _ = database_manager.log_audit(
        audit_user,
        session_id,
        audit_operation,
        audit_table.as_deref(),
        true,
        None,
    );

    if let Some((operation, table_name)) = write_target {
        if let Some(table) = tables.get(&table_name) {
            database_manager.ensure_table(&table_name, table.schema().clone());
            database_manager.update_table_stats(&table_name, table.select_all().len());
        }
        if let Err(error) = database_manager.log_write_after(&table_name, operation, true) {
            println!("Error completing durability log: {}", error);
        }
        if let Err(error) = database_manager.save_state() {
            println!("Error saving database metadata: {}", error);
        }
        let backup_files = collect_backup_files(tables);
        let backup_file_refs = backup_files
            .iter()
            .map(|(filename, data)| (filename.as_str(), data.clone()))
            .collect();
        match database_manager.backup_if_due(backup_file_refs) {
            Ok(Some(backup)) => println!("Automatic backup created: {}", backup.backup_id),
            Ok(None) => {}
            Err(error) => println!("Error creating automatic backup: {}", error),
        }
    }
}

fn split_on_union(input: &str) -> Option<(String, String, bool)> {
    let upper = input.to_uppercase();
    let bytes = input.as_bytes();
    let ubytes = upper.as_bytes();
    let len = bytes.len();
    let mut depth: usize = 0;
    let mut i = 0;
    while i < len {
        if bytes[i] == b'(' {
            depth += 1;
        } else if bytes[i] == b')' {
            if depth > 0 {
                depth -= 1;
            }
        } else if depth == 0 {
            if i + 11 <= len && &ubytes[i..i + 11] == b" UNION ALL " {
                let s1 = input[..i].trim().to_string();
                let s2 = input[i + 11..].trim().to_string();
                return Some((s1, s2, true));
            }
            if i + 7 <= len && &ubytes[i..i + 7] == b" UNION " {
                let s1 = input[..i].trim().to_string();
                let s2 = input[i + 7..].trim().to_string();
                return Some((s1, s2, false));
            }
        }
        i += 1;
    }
    None
}

// Quote a value for the SQL dump. The parser has no escape sequences, so pick a quote char absent from the value.
fn dump_literal(value: &str) -> Result<String, String> {
    if value.contains('\n') || value.contains('\r') {
        return Err(format!(
            "value contains a newline and cannot be exported: {:?}",
            value
        ));
    }
    if value
        .parse::<i64>()
        .map(|n| n.to_string() == value)
        .unwrap_or(false)
    {
        return Ok(value.to_string());
    }
    if !value.contains('\'') {
        return Ok(format!("'{}'", value));
    }
    if !value.contains('"') {
        return Ok(format!("\"{}\"", value));
    }
    Err(format!(
        "value contains both quote characters and cannot be exported: {}",
        value
    ))
}

/// Snapshot the current on-disk table files as a full backup (admin only, no active transaction).
fn backup_database_now(
    session: &SessionState,
    tables: &HashMap<String, Table>,
    tx: &TransactionState,
    database_manager: &mut DatabaseManager,
) -> Result<String, String> {
    if list_users_for_admin(session).is_none() {
        return Err("Administrator login required".to_string());
    }
    if tx.active {
        return Err("BACKUP cannot run inside an active transaction".to_string());
    }
    let files = collect_backup_files(tables);
    let file_refs: Vec<(&str, Vec<u8>)> = files
        .iter()
        .map(|(filename, data)| (filename.as_str(), data.clone()))
        .collect();
    database_manager
        .backup_full(file_refs)
        .map(|backup| backup.backup_id)
}

// Extract the file path after a keyword of the given length, with optional quotes.
fn parse_restore_target(input: &str) -> Option<u64> {
    let parts: Vec<&str> = input.split_whitespace().collect();
    match parts.as_slice() {
        [command, to, timestamp]
            if command.eq_ignore_ascii_case("RESTORE") && to.eq_ignore_ascii_case("TO") =>
        {
            timestamp.parse().ok()
        }
        _ => None,
    }
}

fn restore_database_to(
    timestamp: u64,
    session: &SessionState,
    tables: &mut HashMap<String, Table>,
    schemas: &mut HashMap<String, Vec<String>>,
    constraints: &mut HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    >,
    tx: &TransactionState,
    database_manager: &mut DatabaseManager,
) -> Result<String, String> {
    if list_users_for_admin(session).is_none() {
        return Err("Administrator login required".to_string());
    }
    if tx.active {
        return Err("RESTORE cannot run inside an active transaction".to_string());
    }
    let backup = database_manager
        .full_backup_at_or_before(timestamp)
        .ok_or_else(|| format!("No full backup exists at or before {}", timestamp))?;

    // Safety snapshot of the current state before any file is overwritten.
    let current_files = collect_backup_files(tables);
    let safety_refs: Vec<(&str, Vec<u8>)> = current_files
        .iter()
        .map(|(filename, data)| (filename.as_str(), data.clone()))
        .collect();
    database_manager.backup_full(safety_refs)?;

    database_manager.restore_backup(&backup.backup_id, ".")?;

    // Reload in-memory state from the restored files.
    *schemas = load_schemas();
    tables.clear();
    for (name, schema) in schemas.iter() {
        tables.insert(
            name.clone(),
            Table::new(backup_file_for(name), schema.clone()),
        );
    }
    COLUMN_TYPES.with(|t| *t.borrow_mut() = load_column_types());
    *constraints = load_constraints();
    Ok(backup.backup_id)
}

fn parse_file_arg(input: &str, keyword_len: usize) -> Option<String> {
    let rest = input.trim().get(keyword_len..)?.trim();
    let quoted = rest.len() >= 2
        && ((rest.starts_with('\'') && rest.ends_with('\''))
            || (rest.starts_with('"') && rest.ends_with('"')));
    let path = if quoted {
        &rest[1..rest.len() - 1]
    } else {
        rest
    };
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

fn prepare_statement(input: &str) -> PrepareResult {
    let upper = input.to_uppercase();

    if upper == "BEGIN" || upper == "BEGIN TRANSACTION" {
        PrepareResult::Success(Statement::BeginTransaction)
    } else if upper == "LOGIN" || upper.starts_with("LOGIN ") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() == 3 {
            PrepareResult::Success(Statement::Login {
                username: parts[1].to_string(),
                password: parts[2].to_string(),
            })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper == "LOGOUT" {
        PrepareResult::Success(Statement::Logout)
    } else if upper == "COMMIT" || upper == "COMMIT TRANSACTION" {
        PrepareResult::Success(Statement::CommitTransaction)
    } else if upper.starts_with("EXPORT ") {
        match parse_file_arg(input, 6) {
            Some(path) => PrepareResult::Success(Statement::Export { path }),
            None => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("IMPORT ") {
        match parse_file_arg(input, 6) {
            Some(path) => PrepareResult::Success(Statement::Import { path }),
            None => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("RESTORE ") {
        match parse_restore_target(input) {
            Some(timestamp) => PrepareResult::Success(Statement::Restore { timestamp }),
            None => PrepareResult::UnrecognizedStatement,
        }
    } else if upper == "BACKUP" {
        PrepareResult::Success(Statement::Backup)
    } else if upper == "ROLLBACK" || upper == "ROLLBACK TRANSACTION" {
        PrepareResult::Success(Statement::RollbackTransaction)
    } else if upper.starts_with("INSERT") {
        if upper.contains(" SELECT ") {
            match parser::parse_insert_select(input) {
                Ok((table_name, select_sql)) => {
                    return PrepareResult::Success(Statement::InsertSelect {
                        table_name,
                        select_sql,
                    });
                }
                Err(_) => return PrepareResult::UnrecognizedStatement,
            }
        }
        match parser::parse_insert(input) {
            Ok((table_name, values)) => {
                PrepareResult::Success(Statement::Insert { table_name, values })
            }
            Err(_) => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("UPDATE") {
        match parser::parse_update(input) {
            Ok((table_name, id, assignments)) => PrepareResult::Success(Statement::Update {
                table_name,
                id,
                assignments,
            }),
            Err(_) => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("SELECT") || upper.starts_with("WITH") {
        // Check if this is a CTE (WITH clause)
        if let Ok((Some(cte), main_query)) = parser::parse_cte(input) {
            // CTE found - return it as a special statement that will be handled during execution
            // For now, we'll process it as a regular SELECT but store the CTE info
            // We'll handle CTE substitution in the execute phase
            match parser::parse_select(&main_query) {
                Ok((
                    distinct,
                    cols,
                    from_table,
                    join,
                    None,
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                )) => {
                    // Store CTE in a thread-local or pass it through execution
                    // For now, we'll modify from_table to include CTE execution
                    PrepareResult::Success(Statement::SelectWithCTE {
                        cte_name: cte.name,
                        cte_query: cte.query,
                        distinct,
                        columns: cols,
                        from_table,
                        join,
                        group_by,
                        having,
                        order_by,
                        limit,
                        offset,
                    })
                }
                Ok((
                    distinct,
                    cols,
                    from_table,
                    join,
                    Some((conditions, operators)),
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                )) => PrepareResult::Success(Statement::SelectWithCTEWhere {
                    cte_name: cte.name,
                    cte_query: cte.query,
                    distinct,
                    columns: cols,
                    from_table,
                    join,
                    conditions,
                    operators,
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                }),
                Err(_) => PrepareResult::UnrecognizedStatement,
            }
        } else if let Some((sql1, sql2, all)) = split_on_union(input) {
            return PrepareResult::Success(Statement::Union { sql1, sql2, all });
        } else {
            match parser::parse_select(input) {
                Ok((
                    distinct,
                    cols,
                    from_table,
                    join,
                    None,
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                )) => PrepareResult::Success(Statement::Select {
                    distinct,
                    columns: cols,
                    from_table,
                    join,
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                }),
                Ok((
                    distinct,
                    cols,
                    from_table,
                    join,
                    Some((conditions, operators)),
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                )) => PrepareResult::Success(Statement::SelectWhere {
                    distinct,
                    columns: cols,
                    from_table,
                    join,
                    conditions,
                    operators,
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                }),
                Err(_) => PrepareResult::UnrecognizedStatement,
            }
        }
    } else if upper == "DELETE ALL" {
        PrepareResult::Success(Statement::DeleteAll)
    } else if upper.starts_with("DELETE") {
        if upper.contains("WHERE") {
            match parser::parse_delete_where(input) {
                Ok((table_name, column, value)) => PrepareResult::Success(Statement::DeleteWhere {
                    table_name,
                    column,
                    value,
                }),
                Err(_) => PrepareResult::UnrecognizedStatement,
            }
        } else {
            match parser::parse_delete(input) {
                Ok((table_name, id)) => {
                    PrepareResult::Success(Statement::Delete { table_name, id })
                }
                Err(_) => PrepareResult::UnrecognizedStatement,
            }
        }
    } else if upper.starts_with("CREATE USER ") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() == 5 && parts[3].eq_ignore_ascii_case("PASSWORD") {
            PrepareResult::Success(Statement::CreateUser {
                username: parts[2].to_string(),
                password: parts[3].to_string(),
                role: "user".to_string(),
            })
        } else if parts.len() == 7
            && parts[3].eq_ignore_ascii_case("PASSWORD")
            && parts[5].eq_ignore_ascii_case("ROLE")
        {
            PrepareResult::Success(Statement::CreateUser {
                username: parts[2].to_string(),
                password: parts[4].to_string(),
                role: parts[6].to_string(),
            })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("ALTER USER ") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() == 5 && parts[3].eq_ignore_ascii_case("PASSWORD") {
            PrepareResult::Success(Statement::AlterUser {
                username: parts[1].to_string(),
                password: Some(parts[3].to_string()),
                role: None,
            })
        } else if parts.len() == 5 && parts[3].eq_ignore_ascii_case("ROLE") {
            PrepareResult::Success(Statement::AlterUser {
                username: parts[1].to_string(),
                password: None,
                role: Some(parts[3].to_string()),
            })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("DROP USER ") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() == 3 {
            PrepareResult::Success(Statement::DropUser {
                username: parts[2].to_string(),
            })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("RENAME USER ") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() == 5 && parts[3].eq_ignore_ascii_case("TO") {
            PrepareResult::Success(Statement::RenameUser {
                old_username: parts[2].to_string(),
                new_username: parts[4].to_string(),
            })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("GRANT ") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() == 6
            && parts[2].eq_ignore_ascii_case("ON")
            && parts[4].eq_ignore_ascii_case("TO")
        {
            PrepareResult::Success(Statement::Grant {
                username: parts[5].to_string(),
                privilege: parts[1].to_string(),
                table_name: parts[3].to_string(),
            })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("REVOKE ") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() == 6
            && parts[2].eq_ignore_ascii_case("ON")
            && parts[4].eq_ignore_ascii_case("FROM")
        {
            PrepareResult::Success(Statement::Revoke {
                username: parts[5].to_string(),
                privilege: parts[1].to_string(),
                table_name: parts[3].to_string(),
            })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("CREATE TABLE") {
        match parser::parse_create_table_with_types(input) {
            Ok((
                (
                    table_name,
                    columns,
                    primary_key,
                    unique_columns,
                    column_defaults,
                    not_null_columns,
                ),
                column_types,
                foreign_keys,
            )) => PrepareResult::Success(Statement::CreateTable {
                table_name,
                columns,
                primary_key,
                unique_columns,
                column_defaults,
                not_null_columns,
                column_types,
                foreign_keys,
            }),
            Err(_) => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("ALTER TABLE") {
        match parser::parse_alter_table(input) {
            Ok((table_name, action)) => match action {
                parser::AlterTableAction::Rename(new_name) => {
                    PrepareResult::Success(Statement::AlterTableRename {
                        table_name,
                        new_name,
                    })
                }
                parser::AlterTableAction::AddColumn(column) => {
                    PrepareResult::Success(Statement::AlterTableAddColumn { table_name, column })
                }
                parser::AlterTableAction::DropColumn(column) => {
                    PrepareResult::Success(Statement::AlterTableDropColumn { table_name, column })
                }
            },
            Err(_) => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("DROP TABLE") {
        match parser::parse_drop_table(input) {
            Ok(table_name) => PrepareResult::Success(Statement::DropTable { table_name }),
            Err(_) => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("TRUNCATE TABLE") {
        match parser::parse_truncate_table(input) {
            Ok(table_name) => PrepareResult::Success(Statement::TruncateTable { table_name }),
            Err(_) => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("CREATE VIEW") {
        // CREATE VIEW view_name AS SELECT ...
        if let Some(as_idx) = input.to_uppercase().find(" AS ") {
            let view_part = &input[..as_idx].trim();
            let select_part = &input[as_idx + 4..].trim();

            // Extract view name: CREATE VIEW view_name
            let parts: Vec<&str> = view_part.split_whitespace().collect();
            if parts.len() >= 3 {
                let view_name = parts[2].to_string();
                let select_query = select_part.to_string();
                PrepareResult::Success(Statement::CreateView {
                    view_name,
                    select_query,
                })
            } else {
                PrepareResult::UnrecognizedStatement
            }
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("DROP VIEW") {
        // DROP VIEW view_name
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() >= 3 {
            let view_name = parts[2].to_string();
            PrepareResult::Success(Statement::DropView { view_name })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("DESCRIBE") || upper.starts_with("DESC") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        let table_name = if parts.len() >= 2 && parts[1].eq_ignore_ascii_case("TABLE") {
            parts.get(2).map(|name| (*name).to_string())
        } else {
            parts.get(1).map(|name| (*name).to_string())
        };
        match table_name {
            Some(table_name) => PrepareResult::Success(Statement::Describe { table_name }),
            None => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("SHOW STATS") {
        // Parse SHOW STATS [table_name] - table_name is optional to show all
        let parts: Vec<&str> = input.split_whitespace().collect();
        let table_name = if parts.len() >= 3 {
            Some(parts[2].to_string())
        } else {
            None
        };
        PrepareResult::Success(Statement::ShowStats { table_name })
    } else if upper.starts_with("SHOW TABLES") {
        PrepareResult::Success(Statement::ShowTables)
    } else if upper == "SHOW USERS" {
        PrepareResult::Success(Statement::ShowUsers)
    } else if upper == "SHOW GRANTS" {
        PrepareResult::Success(Statement::ShowGrants { username: None })
    } else if upper.starts_with("SHOW GRANTS FOR ") {
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() == 4 && parts[2].eq_ignore_ascii_case("FOR") {
            PrepareResult::Success(Statement::ShowGrants {
                username: Some(parts[3].to_string()),
            })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else if upper.starts_with("SHOW INDEX STATS") {
        PrepareResult::Success(Statement::ShowIndexStats)
    } else if upper.starts_with("SHOW INDEXES") || upper.starts_with("SHOW INDEX") {
        PrepareResult::Success(Statement::ShowIndexes)
    } else if upper.starts_with("CREATE INDEX") {
        match parser::parse_create_index(input) {
            Ok(def) => PrepareResult::Success(Statement::CreateIndex {
                index_name: def.index_name,
                table_name: def.table_name,
                column_names: def.column_names,
            }),
            Err(_) => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("DROP INDEX") {
        match parser::parse_drop_index(input) {
            Ok(index_name) => PrepareResult::Success(Statement::DropIndex { index_name }),
            Err(_) => PrepareResult::UnrecognizedStatement,
        }
    } else if upper.starts_with("ANALYZE") {
        // Accept both "ANALYZE table_name" and "ANALYZE TABLE table_name"
        let parts: Vec<&str> = input.split_whitespace().collect();
        if parts.len() >= 2 {
            let table_name = if parts.len() >= 3 && parts[1].to_uppercase() == "TABLE" {
                parts[2].to_string()
            } else {
                parts[1].to_string()
            };
            PrepareResult::Success(Statement::Analyze { table_name })
        } else {
            PrepareResult::UnrecognizedStatement
        }
    } else {
        PrepareResult::UnrecognizedStatement
    }
}

// Helper function to group rows by specific columns
fn group_rows_by_columns<'a>(
    rows: Vec<&'a Row>,
    group_by_cols: &[String],
    schema: &[String],
) -> std::collections::HashMap<String, Vec<&'a Row>> {
    let mut groups: std::collections::HashMap<String, Vec<&'a Row>> =
        std::collections::HashMap::new();

    for row in rows {
        let mut group_key = Vec::new();
        for col in group_by_cols {
            if schema.iter().any(|c| c == col) {
                group_key.push(row.get_value(col).unwrap_or("NULL".to_string()));
            } else {
                group_key.push("NULL".to_string());
            }
        }
        let key = group_key.join("|");
        groups.entry(key).or_default().push(row);
    }

    groups
}

// Helper function to compute aggregate value for a group of rows
fn compute_aggregate(agg: &AggregateColumn, rows: &[&Row], schema: &[String]) -> String {
    match agg {
        AggregateColumn::Regular(col) => {
            // For regular columns in GROUP BY, just return the first row's value
            if let Some(first_row) = rows.first() {
                if schema.iter().any(|c| c == col) {
                    first_row.get_value(col).unwrap_or("NULL".to_string())
                } else {
                    "NULL".to_string()
                }
            } else {
                "NULL".to_string()
            }
        }
        AggregateColumn::Count(col_opt) => match col_opt {
            None => rows.len().to_string(), // COUNT(*)
            Some(col) => {
                // COUNT(col) - count non-null values
                let count = rows
                    .iter()
                    .filter(|row| {
                        if schema.iter().any(|c| c == col) {
                            row.get_value(col).map(|v| !v.is_empty()).unwrap_or(false)
                        } else {
                            false
                        }
                    })
                    .count();
                count.to_string()
            }
        },
        AggregateColumn::CountDistinct(col) => {
            // COUNT(DISTINCT col) - count unique values
            let mut unique_values = std::collections::HashSet::new();
            if schema.iter().any(|c| c == col) {
                for row in rows {
                    if let Some(val) = row.get_value(col) {
                        if !val.is_empty() {
                            unique_values.insert(val);
                        }
                    }
                }
            }
            unique_values.len().to_string()
        }
        AggregateColumn::Sum(col) => {
            let sum: f64 = rows
                .iter()
                .filter_map(|row| row.get_value(col))
                .filter_map(|v| v.parse::<f64>().ok())
                .sum();
            format!("{:.0}", sum)
        }
        AggregateColumn::Avg(col) => {
            let values: Vec<f64> = rows
                .iter()
                .filter_map(|row| row.get_value(col))
                .filter_map(|v| v.parse::<f64>().ok())
                .collect();
            if values.is_empty() {
                "NULL".to_string()
            } else {
                let avg = values.iter().sum::<f64>() / values.len() as f64;
                format!("{:.2}", avg)
            }
        }
        AggregateColumn::Min(col) => {
            if !schema.iter().any(|c| c == col) {
                return "NULL".to_string();
            }
            let values: Vec<String> = rows.iter().filter_map(|row| row.get_value(col)).collect();
            if values.is_empty() {
                return "NULL".to_string();
            }
            if values.iter().all(|v| v.parse::<f64>().is_ok()) {
                let nums: Vec<f64> = values
                    .iter()
                    .filter_map(|v| v.parse::<f64>().ok())
                    .collect();
                nums.iter()
                    .cloned()
                    .reduce(f64::min)
                    .map(|v| format!("{:.0}", v))
                    .unwrap_or_else(|| "NULL".to_string())
            } else {
                values.iter().min().cloned().unwrap_or("NULL".to_string())
            }
        }
        AggregateColumn::Max(col) => {
            if !schema.iter().any(|c| c == col) {
                return "NULL".to_string();
            }
            let values: Vec<String> = rows.iter().filter_map(|row| row.get_value(col)).collect();
            if values.is_empty() {
                return "NULL".to_string();
            }
            if values.iter().all(|v| v.parse::<f64>().is_ok()) {
                let nums: Vec<f64> = values
                    .iter()
                    .filter_map(|v| v.parse::<f64>().ok())
                    .collect();
                nums.iter()
                    .cloned()
                    .reduce(f64::max)
                    .map(|v| format!("{:.0}", v))
                    .unwrap_or_else(|| "NULL".to_string())
            } else {
                values.iter().max().cloned().unwrap_or("NULL".to_string())
            }
        }
        AggregateColumn::StringAgg(expr, sep) => {
            // Concatenate non-null values from rows using the separator
            if !schema.iter().any(|c| c == expr) {
                return "NULL".to_string();
            }
            let mut parts: Vec<String> = Vec::new();
            for row in rows {
                if let Some(val) = row.get_value(expr) {
                    if !val.is_empty() && val != "NULL" {
                        parts.push(val);
                    }
                }
            }
            if parts.is_empty() {
                "NULL".to_string()
            } else {
                parts.join(sep)
            }
        }
        AggregateColumn::Median(expr) => {
            // Calculate the median of numeric values
            if !schema.iter().any(|c| c == expr) {
                return "NULL".to_string();
            }
            let mut values: Vec<f64> = Vec::new();
            for row in rows {
                if let Some(val) = row.get_value(expr) {
                    if !val.is_empty() && val != "NULL" {
                        if let Ok(num) = val.parse::<f64>() {
                            values.push(num);
                        }
                    }
                }
            }
            if values.is_empty() {
                return "NULL".to_string();
            }
            // Sort values
            values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let len = values.len();
            if len % 2 == 1 {
                // Odd count: return middle value
                format!("{}", values[len / 2])
            } else {
                // Even count: return average of two middle values
                let mid1 = values[len / 2 - 1];
                let mid2 = values[len / 2];
                format!("{}", (mid1 + mid2) / 2.0)
            }
        }
        AggregateColumn::Mode(col_name) => {
            use std::collections::HashMap;
            let mut frequency: HashMap<String, usize> = HashMap::new();

            // Count frequencies of all non-NULL values
            for row in rows {
                if let Some(val) = row.get_value(col_name) {
                    // Skip NULL or empty values
                    if !val.is_empty() && val != "NULL" {
                        *frequency.entry(val).or_insert(0) += 1;
                    }
                }
            }

            if frequency.is_empty() {
                "NULL".to_string()
            } else {
                // Find the value with the maximum frequency
                frequency
                    .into_iter()
                    .max_by_key(|&(_, count)| count)
                    .map(|(value, _)| value)
                    .unwrap_or_else(|| "NULL".to_string())
            }
        }
        AggregateColumn::Variance(col_name) => {
            let mut values: Vec<f64> = Vec::new();

            // Collect all non-NULL numeric values
            for row in rows {
                if let Some(val) = row.get_value(col_name) {
                    // Skip NULL or empty values
                    if !val.is_empty() && val != "NULL" {
                        if let Ok(num) = val.parse::<f64>() {
                            values.push(num);
                        }
                    }
                }
            }

            if values.is_empty() {
                "NULL".to_string()
            } else {
                // Calculate variance: VAR(X) = Σ(xi - μ)² / n
                let mean = values.iter().sum::<f64>() / values.len() as f64;
                let sum_squared_diffs: f64 = values.iter().map(|x| (x - mean).powi(2)).sum();
                let variance = sum_squared_diffs / values.len() as f64;
                variance.to_string()
            }
        }
        AggregateColumn::StddevPop(col_name) => {
            let mut values: Vec<f64> = Vec::new();

            // Collect all non-NULL numeric values
            for row in rows {
                if let Some(val) = row.get_value(col_name) {
                    // Skip NULL or empty values
                    if !val.is_empty() && val != "NULL" {
                        if let Ok(num) = val.parse::<f64>() {
                            values.push(num);
                        }
                    }
                }
            }

            if values.is_empty() {
                "NULL".to_string()
            } else {
                // Population variance then square root
                let mean = values.iter().sum::<f64>() / values.len() as f64;
                let sum_squared_diffs: f64 = values.iter().map(|x| (x - mean).powi(2)).sum();
                let variance = sum_squared_diffs / values.len() as f64;
                let stddev = variance.sqrt();
                stddev.to_string()
            }
        }
        AggregateColumn::StddevSamp(col_name) => {
            let mut values: Vec<f64> = Vec::new();

            for row in rows {
                if let Some(val) = row.get_value(col_name) {
                    if !val.is_empty() && val != "NULL" {
                        if let Ok(num) = val.parse::<f64>() {
                            values.push(num);
                        }
                    }
                }
            }

            if values.len() < 2 {
                "NULL".to_string()
            } else {
                let mean = values.iter().sum::<f64>() / values.len() as f64;
                let sum_squared_diffs: f64 = values.iter().map(|x| (x - mean).powi(2)).sum();
                let variance_samp = sum_squared_diffs / (values.len() as f64 - 1.0);
                let stddev = variance_samp.sqrt();
                stddev.to_string()
            }
        }
        AggregateColumn::VarSamp(col_name) => {
            let mut values: Vec<f64> = Vec::new();

            // Collect all non-NULL numeric values
            for row in rows {
                if let Some(val) = row.get_value(col_name) {
                    if !val.is_empty() && val != "NULL" {
                        if let Ok(num) = val.parse::<f64>() {
                            values.push(num);
                        }
                    }
                }
            }

            if values.len() < 2 {
                "NULL".to_string()
            } else {
                let mean = values.iter().sum::<f64>() / values.len() as f64;
                let sum_squared_diffs: f64 = values.iter().map(|x| (x - mean).powi(2)).sum();
                let variance_samp = sum_squared_diffs / (values.len() as f64 - 1.0);
                variance_samp.to_string()
            }
        }

        AggregateColumn::PercentileDisc(col_name, perc_str) => {
            if !schema.iter().any(|c| c == col_name) {
                return "NULL".to_string();
            }
            let mut values: Vec<f64> = Vec::new();
            for row in rows {
                if let Some(val) = row.get_value(col_name) {
                    if !val.is_empty() && val != "NULL" {
                        if let Ok(num) = val.parse::<f64>() {
                            values.push(num);
                        }
                    }
                }
            }
            if values.is_empty() {
                return "NULL".to_string();
            }
            let p: f64 = match perc_str.parse::<f64>() {
                Ok(v) => v,
                Err(_) => return "NULL".to_string(),
            };
            if p < 0.0 || p > 1.0 {
                return "NULL".to_string();
            }
            values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let n = values.len();
            // ordinal selection: ceil(p * n) -> position 1..n
            let mut pos = (p * n as f64).ceil() as usize;
            if pos == 0 {
                pos = 1;
            }
            if pos > n {
                pos = n;
            }
            values[pos - 1].to_string()
        }
        AggregateColumn::PercentileCont(col_name, perc_str) => {
            if !schema.iter().any(|c| c == col_name) {
                return "NULL".to_string();
            }
            let mut values: Vec<f64> = Vec::new();
            for row in rows {
                if let Some(val) = row.get_value(col_name) {
                    if !val.is_empty() && val != "NULL" {
                        if let Ok(num) = val.parse::<f64>() {
                            values.push(num);
                        }
                    }
                }
            }
            if values.is_empty() {
                return "NULL".to_string();
            }
            let p: f64 = match perc_str.parse::<f64>() {
                Ok(v) => v,
                Err(_) => return "NULL".to_string(),
            };
            if p < 0.0 || p > 1.0 {
                return "NULL".to_string();
            }
            values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let m = values.len() as f64;
            if m == 1.0 {
                return values[0].to_string();
            }
            let rank = p * (m - 1.0);
            let lower = rank.floor() as usize;
            let upper = rank.ceil() as usize;
            if lower == upper {
                return values[lower].to_string();
            }
            let frac = rank - (lower as f64);
            let v = values[lower] + frac * (values[upper] - values[lower]);
            v.to_string()
        }

        AggregateColumn::ApproxPercentile(col_name, perc_str) => {
            // P² streaming estimator implementation
            if !schema.iter().any(|c| c == col_name) {
                return "NULL".to_string();
            }
            let p: f64 = match perc_str.parse::<f64>() {
                Ok(v) => v,
                Err(_) => return "NULL".to_string(),
            };
            if p < 0.0 || p > 1.0 {
                return "NULL".to_string();
            }

            let mut estimator = P2Estimator::new(p);
            let mut any = false;
            for row in rows {
                if let Some(val) = row.get_value(col_name) {
                    if !val.is_empty() && val != "NULL" {
                        if let Ok(num) = val.parse::<f64>() {
                            estimator.add(num);
                            any = true;
                        }
                    }
                }
            }
            if !any {
                return "NULL".to_string();
            }
            if let Some(res) = estimator.result() {
                return res.to_string();
            }
            "NULL".to_string()
        }
        AggregateColumn::Corr(a_name, b_name) => {
            // Require both columns to exist in schema
            if !schema.iter().any(|c| c == a_name) || !schema.iter().any(|c| c == b_name) {
                return "NULL".to_string();
            }
            let mut pairs: Vec<(f64, f64)> = Vec::new();
            for row in rows {
                if let (Some(a_val), Some(b_val)) = (row.get_value(a_name), row.get_value(b_name)) {
                    if !a_val.is_empty() && a_val != "NULL" && !b_val.is_empty() && b_val != "NULL"
                    {
                        if let (Ok(x), Ok(y)) = (a_val.parse::<f64>(), b_val.parse::<f64>()) {
                            pairs.push((x, y));
                        }
                    }
                }
            }

            if pairs.len() < 2 {
                return "NULL".to_string();
            }

            let n = pairs.len() as f64;
            let mean_x = pairs.iter().map(|(x, _)| x).sum::<f64>() / n;
            let mean_y = pairs.iter().map(|(_, y)| y).sum::<f64>() / n;

            // Sample covariance and sample variances (denominator n-1)
            let mut cov_sum = 0.0;
            let mut var_x_sum = 0.0;
            let mut var_y_sum = 0.0;
            for (x, y) in &pairs {
                cov_sum += (x - mean_x) * (y - mean_y);
                var_x_sum += (x - mean_x).powi(2);
                var_y_sum += (y - mean_y).powi(2);
            }
            let denom = n - 1.0;
            let cov_samp = cov_sum / denom;
            let var_x_samp = var_x_sum / denom;
            let var_y_samp = var_y_sum / denom;

            if var_x_samp == 0.0 || var_y_samp == 0.0 {
                return "NULL".to_string();
            }

            let corr = cov_samp / (var_x_samp.sqrt() * var_y_samp.sqrt());
            corr.to_string()
        }
    }
}

// Helper function to evaluate HAVING conditions on grouped results
fn evaluate_having_condition(
    condition: &(String, String, String),
    agg_cols: &[AggregateColumn],
    values: &[String],
) -> bool {
    let (col, op, expected) = condition;

    // Find the index of the aggregate function in the select columns
    let col_lower = col.to_lowercase();
    let agg_idx = agg_cols.iter().position(|agg| match agg {
        AggregateColumn::Count(None) => col_lower == "count(*)",
        AggregateColumn::Count(Some(c)) => col_lower == format!("count({})", c),
        AggregateColumn::CountDistinct(c) => col_lower == format!("count(distinct {})", c),
        AggregateColumn::Sum(c) => col_lower == format!("sum({})", c),
        AggregateColumn::Avg(c) => col_lower == format!("avg({})", c),
        AggregateColumn::Min(c) => col_lower == format!("min({})", c),
        AggregateColumn::Max(c) => col_lower == format!("max({})", c),
        AggregateColumn::StringAgg(a, b) => col_lower == format!("string_agg({},{})", a, b),
        AggregateColumn::Median(c) => col_lower == format!("median({})", c),
        AggregateColumn::Mode(c) => col_lower == format!("mode({})", c),
        AggregateColumn::Variance(c) => col_lower == format!("variance({})", c),
        AggregateColumn::StddevPop(c) => col_lower == format!("stddev_pop({})", c),
        AggregateColumn::StddevSamp(c) => {
            col_lower == format!("stddev_samp({})", c) || col_lower == format!("stddev({})", c)
        }
        AggregateColumn::PercentileCont(c, p) => {
            col_lower == format!("percentile_cont({},{})", c, p)
        }
        AggregateColumn::PercentileDisc(c, p) => {
            col_lower == format!("percentile_disc({},{})", c, p)
        }
        AggregateColumn::ApproxPercentile(c, p) => {
            col_lower == format!("approx_percentile({},{})", c, p)
        }
        AggregateColumn::VarSamp(c) => col_lower == format!("var_samp({})", c),
        AggregateColumn::Corr(a, b) => col_lower == format!("corr({},{})", a, b),
        AggregateColumn::Regular(c) => col_lower == c.to_lowercase(),
    });

    if let Some(idx) = agg_idx {
        let actual = &values[idx];

        // Try to parse as numbers for numeric comparison
        if let (Ok(actual_num), Ok(expected_num)) = (actual.parse::<f64>(), expected.parse::<f64>())
        {
            match op.as_str() {
                "=" => (actual_num - expected_num).abs() < 0.0001,
                "!=" => (actual_num - expected_num).abs() >= 0.0001,
                ">" => actual_num > expected_num,
                "<" => actual_num < expected_num,
                ">=" => actual_num >= expected_num,
                "<=" => actual_num <= expected_num,
                _ => false,
            }
        } else {
            // String comparison
            match op.as_str() {
                "=" => actual == expected,
                "!=" => actual != expected,
                ">" => actual > expected,
                "<" => actual < expected,
                ">=" => actual >= expected,
                "<=" => actual <= expected,
                _ => false,
            }
        }
    } else {
        false
    }
}

// Helper function to check if grouped results pass HAVING conditions
#[allow(clippy::type_complexity)]
fn passes_having_filter(
    having: &Option<(Vec<(String, String, String)>, Vec<String>)>,
    agg_cols: &[AggregateColumn],
    values: &[String],
) -> bool {
    match having {
        None => true, // No HAVING clause, all pass
        Some((conditions, operators)) => {
            if conditions.is_empty() {
                return true;
            }

            // Evaluate first condition
            let mut result = evaluate_having_condition(&conditions[0], agg_cols, values);

            // Evaluate remaining conditions with operators
            for (i, condition) in conditions.iter().enumerate().skip(1) {
                let condition_result = evaluate_having_condition(condition, agg_cols, values);
                if let Some(op) = operators.get(i - 1) {
                    result = match op.as_str() {
                        "AND" => result && condition_result,
                        "OR" => result || condition_result,
                        _ => result,
                    };
                }
            }

            result
        }
    }
}

fn execute_statement(
    statement: Statement,
    tables: &mut HashMap<String, Table>,
    schemas: &mut HashMap<String, Vec<String>>,
    views: &mut HashMap<String, String>,
    constraints: &mut HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    >,
    indexes: &mut HashMap<String, (String, Vec<String>)>, // index_name -> (table_name, column_names)
    tx: &mut TransactionState,
) {
    fn get_schema_for(name: &str, schemas: &HashMap<String, Vec<String>>) -> Vec<String> {
        let name_lower = name.to_lowercase();
        schemas.get(&name_lower).cloned().unwrap_or_else(|| {
            vec![
                "id".to_string(),
                "username".to_string(),
                "email".to_string(),
            ]
        })
    }

    // Load a table by name from the registry, or create it if it doesn't exist
    fn load_table_by_name<'a>(
        name: &str,
        tables: &'a mut HashMap<String, Table>,
        schemas: &HashMap<String, Vec<String>>,
        indexes: &HashMap<String, (String, Vec<String>)>,
    ) -> &'a mut Table {
        let name_lower = name.to_lowercase();
        let schema = get_schema_for(&name_lower, schemas);
        let fresh = !tables.contains_key(&name_lower);
        let table = tables
            .entry(name_lower.clone())
            .or_insert_with(|| Table::new(table_file_for(&name_lower), schema));
        if fresh {
            apply_table_indexes(table, &name_lower, indexes);
        }
        table
    }

    // Get default table for backward compatibility with existing code
    fn get_default_table<'a>(
        tables: &'a mut HashMap<String, Table>,
        schemas: &HashMap<String, Vec<String>>,
        indexes: &HashMap<String, (String, Vec<String>)>,
    ) -> &'a mut Table {
        load_table_by_name("users", tables, schemas, indexes)
    }

    // Check if an index exists for (table, column) and return the index name if found
    // A composite index matches when the column is its leftmost column
    fn find_index_for<'a>(
        table_name: &str,
        column_name: &str,
        indexes: &'a HashMap<String, (String, Vec<String>)>,
    ) -> Option<&'a str> {
        let tbl = table_name.to_lowercase();
        let col = column_name.to_lowercase();
        for (idx_name, (t, cols)) in indexes.iter() {
            if t == &tbl && cols.first() == Some(&col) {
                return Some(idx_name.as_str());
            }
        }
        None
    }

    // Extract column name from qualified name (e.g., "users.id" -> "id")
    fn extract_column_name(qualified: &str) -> &str {
        if let Some(idx) = qualified.rfind('.') {
            &qualified[idx + 1..]
        } else {
            qualified
        }
    }

    fn execute_subquery_for_in(
        subquery_sql: &str,
        tables: &mut HashMap<String, Table>,
        schemas: &HashMap<String, Vec<String>>,
        indexes: &HashMap<String, (String, Vec<String>)>,
    ) -> Result<Vec<String>, String> {
        let (
            distinct,
            cols,
            from_table,
            join,
            where_clause,
            group_by,
            having,
            order_by,
            limit,
            offset,
        ) = parser::parse_select(subquery_sql)?;

        if join.is_some() || group_by.is_some() || having.is_some() {
            return Err(
                "Subquery only supports simple SELECT without JOIN/GROUP BY/HAVING".to_string(),
            );
        }

        let cols = cols.ok_or_else(|| "Subquery must select a column".to_string())?;
        if cols.len() != 1 {
            return Err("Subquery must select exactly one column".to_string());
        }

        let col = cols[0].clone();
        if col == "*" || col.contains('(') {
            return Err("Subquery column must be a simple column".to_string());
        }

        let table_name = from_table.unwrap_or_else(|| "users".to_string());
        let mut rows = {
            let tbl = load_table_by_name(&table_name, tables, schemas, indexes);
            match where_clause {
                None => tbl.select_all(),
                Some((conditions, operators)) => {
                    tbl.select_where_complex(&conditions, &operators)?
                }
            }
        };

        rows = apply_sorting(rows, order_by);
        rows = apply_distinct(rows, distinct);
        rows = apply_offset_limit(rows, offset, limit);

        let col_name = extract_column_name(&col);
        let mut values = Vec::new();
        for row in rows {
            if let Some(val) = row.get_value(col_name) {
                values.push(val);
            } else {
                return Err("Invalid column in subquery".to_string());
            }
        }
        Ok(values)
    }

    fn resolve_in_subqueries(
        conditions: &[(String, String, String)],
        tables: &mut HashMap<String, Table>,
        schemas: &HashMap<String, Vec<String>>,
        indexes: &HashMap<String, (String, Vec<String>)>,
    ) -> Result<Vec<(String, String, String)>, String> {
        let mut resolved = Vec::new();
        for (col, op, val) in conditions.iter() {
            if op == "IN_SUBQUERY" {
                let values = execute_subquery_for_in(val, tables, schemas, indexes)?;
                resolved.push((col.clone(), "IN".to_string(), values.join(",")));
            } else if op == "NOT_IN_SUBQUERY" {
                let values = execute_subquery_for_in(val, tables, schemas, indexes)?;
                resolved.push((col.clone(), "NOT_IN".to_string(), values.join(",")));
            } else if op == "EXISTS_SUBQUERY" {
                let values = execute_subquery_for_in(val, tables, schemas, indexes)?;
                let resolved_op = if values.is_empty() {
                    "CONST_FALSE"
                } else {
                    "CONST_TRUE"
                };
                resolved.push((col.clone(), resolved_op.to_string(), String::new()));
            } else if op == "NOT_EXISTS_SUBQUERY" {
                let values = execute_subquery_for_in(val, tables, schemas, indexes)?;
                let resolved_op = if values.is_empty() {
                    "CONST_TRUE"
                } else {
                    "CONST_FALSE"
                };
                resolved.push((col.clone(), resolved_op.to_string(), String::new()));
            } else {
                resolved.push((col.clone(), op.clone(), val.clone()));
            }
        }
        Ok(resolved)
    }

    // Apply JOIN based on join type and return combined rows
    fn apply_join(
        left_rows: Vec<&Row>,
        left_key: &str,
        right_table: &Table,
        right_key: &str,
        join_type: parser::JoinType,
    ) -> Vec<JoinedRow> {
        let mut result = Vec::new();

        // Extract actual column names from qualified names
        let left_col = extract_column_name(left_key);
        let right_col = extract_column_name(right_key);

        match join_type {
            parser::JoinType::Inner => {
                // INNER JOIN: only rows with matches in right table
                for lr in left_rows {
                    let left_val = match left_col {
                        "id" => lr.id.to_string(),
                        "username" => lr.username.clone(),
                        "email" => lr.email.clone(),
                        _ => "".to_string(),
                    };
                    if left_val.is_empty() {
                        continue;
                    }
                    if let Ok(rrs) = right_table.select_where(right_col, "=", &left_val) {
                        for rr in rrs {
                            result.push(JoinedRow::from_both(lr, rr));
                        }
                    }
                }
            }
            parser::JoinType::Left => {
                // LEFT JOIN: all left rows, with right data if available
                for lr in left_rows {
                    let left_val = match left_col {
                        "id" => lr.id.to_string(),
                        "username" => lr.username.clone(),
                        "email" => lr.email.clone(),
                        _ => "".to_string(),
                    };

                    let mut found_match = false;
                    if !left_val.is_empty() {
                        if let Ok(rrs) = right_table.select_where(right_col, "=", &left_val) {
                            for rr in rrs {
                                result.push(JoinedRow::from_both(lr, rr));
                                found_match = true;
                            }
                        }
                    }

                    if !found_match {
                        result.push(JoinedRow::from_left_only(lr));
                    }
                }
            }
            parser::JoinType::Right => {
                // RIGHT JOIN: only left rows that match right table
                for lr in left_rows {
                    let left_val = match left_col {
                        "id" => lr.id.to_string(),
                        "username" => lr.username.clone(),
                        "email" => lr.email.clone(),
                        _ => "".to_string(),
                    };
                    if left_val.is_empty() {
                        continue;
                    }
                    if let Ok(rrs) = right_table.select_where(right_col, "=", &left_val) {
                        for rr in rrs {
                            result.push(JoinedRow::from_both(lr, rr));
                        }
                    }
                }
            }
        }

        result
    }

    // Evaluate a single condition against a JoinedRow, supporting qualified names
    fn eval_joined_condition(
        jrow: &JoinedRow,
        condition: &(String, String, String),
        left_table_name: &str,
        right_table_name: &str,
    ) -> bool {
        let (column, operator, value) = condition;
        let (target_table, col_name) = if let Some(idx) = column.find('.') {
            (column[..idx].to_lowercase(), extract_column_name(column))
        } else {
            (left_table_name.to_string(), extract_column_name(column))
        };

        // Handle IS NULL / IS NOT NULL
        if operator == "IS NULL" || operator == "IS NOT NULL" {
            let is_null = if target_table == left_table_name {
                false // Left side never NULL in joined row
            } else if target_table == right_table_name {
                match col_name {
                    "id" => jrow.right_id.is_none(),
                    "username" => jrow.right_username.is_none(),
                    "email" => jrow.right_email.is_none(),
                    _ => false,
                }
            } else {
                false
            };
            return if operator == "IS NULL" {
                is_null
            } else {
                !is_null
            };
        }

        // Helpers for comparisons
        fn cmp_u32(val: u32, op: &str, rhs: &str) -> bool {
            let r = rhs.parse::<i64>().unwrap_or(0);
            let l = val as i64;
            match op {
                "=" => l == r,
                "!=" => l != r,
                ">" => l > r,
                "<" => l < r,
                ">=" => l >= r,
                "<=" => l <= r,
                "BETWEEN" => {
                    let parts: Vec<&str> = rhs.split(',').collect();
                    if parts.len() != 2 {
                        return false;
                    }
                    let min_val = parts[0].parse::<i64>().unwrap_or(0);
                    let max_val = parts[1].parse::<i64>().unwrap_or(0);
                    l >= min_val && l <= max_val
                }
                "IN" => rhs
                    .split(',')
                    .filter_map(|v| v.trim().parse::<i64>().ok())
                    .any(|v| v == l),
                _ => false,
            }
        }
        fn cmp_str(val: &str, op: &str, rhs: &str) -> bool {
            match op {
                "=" => val == rhs,
                "LIKE" => pattern_match(val, rhs),
                "IN" => rhs.split(',').any(|v| v.trim() == val),
                _ => false,
            }
        }
        fn cmp_opt_u32(val: Option<u32>, op: &str, rhs: &str) -> bool {
            match val {
                Some(v) => cmp_u32(v, op, rhs),
                None => false,
            }
        }
        fn cmp_opt_str(val: Option<&String>, op: &str, rhs: &str) -> bool {
            match val {
                Some(v) => cmp_str(v, op, rhs),
                None => false,
            }
        }
        fn pattern_match(text: &str, pattern: &str) -> bool {
            let text_chars: Vec<char> = text.chars().collect();
            let pattern_chars: Vec<char> = pattern.chars().collect();
            pattern_match_recursive(&text_chars, &pattern_chars, 0, 0)
        }
        fn pattern_match_recursive(
            text: &[char],
            pattern: &[char],
            t_idx: usize,
            p_idx: usize,
        ) -> bool {
            if p_idx >= pattern.len() && t_idx >= text.len() {
                return true;
            }
            if p_idx >= pattern.len() {
                return false;
            }
            if pattern[p_idx] == '%' {
                if pattern_match_recursive(text, pattern, t_idx, p_idx + 1) {
                    return true;
                }
                if t_idx < text.len() {
                    return pattern_match_recursive(text, pattern, t_idx + 1, p_idx);
                }
                return false;
            }
            if t_idx >= text.len() {
                return false;
            }
            if pattern[p_idx] == '_' || pattern[p_idx] == text[t_idx] {
                return pattern_match_recursive(text, pattern, t_idx + 1, p_idx + 1);
            }
            false
        }

        if target_table == left_table_name {
            match col_name {
                "id" => cmp_u32(jrow.left_id, operator.as_str(), value),
                "username" => cmp_str(&jrow.left_username, operator.as_str(), value),
                "email" => cmp_str(&jrow.left_email, operator.as_str(), value),
                _ => false,
            }
        } else if target_table == right_table_name {
            match col_name {
                "id" => cmp_opt_u32(jrow.right_id, operator.as_str(), value),
                "username" => cmp_opt_str(jrow.right_username.as_ref(), operator.as_str(), value),
                "email" => cmp_opt_str(jrow.right_email.as_ref(), operator.as_str(), value),
                _ => false,
            }
        } else {
            false
        }
    }

    // Filter joined rows using complex conditions with AND/OR precedence
    fn filter_joined_rows(
        jrows: Vec<JoinedRow>,
        conditions: &[(String, String, String)],
        operators: &[String],
        left_table_name: &str,
        right_table_name: &str,
    ) -> Vec<JoinedRow> {
        if conditions.is_empty() {
            return jrows;
        }
        let mut result = Vec::new();
        for j in jrows.into_iter() {
            let mut matches = eval_joined_condition(
                &j,
                &conditions[conditions.len() - 1],
                left_table_name,
                right_table_name,
            );
            for i in (0..operators.len()).rev() {
                let cond_res =
                    eval_joined_condition(&j, &conditions[i], left_table_name, right_table_name);
                match operators[i].as_str() {
                    "AND" => matches = cond_res && matches,
                    "OR" => matches = cond_res || matches,
                    _ => {}
                }
            }
            if matches {
                result.push(j);
            }
        }
        result
    }

    match statement {
        Statement::Login { .. }
        | Statement::Logout
        | Statement::CreateUser { .. }
        | Statement::AlterUser { .. }
        | Statement::DropUser { .. }
        | Statement::RenameUser { .. }
        | Statement::Grant { .. }
        | Statement::Revoke { .. } => {
            return;
        }
        Statement::BeginTransaction => {
            if tx.active {
                println!("Error: Transaction already active");
                return;
            }

            tx.table_snapshots.clear();
            for (name, table) in tables.iter() {
                let rows: Vec<Row> = table.select_all().iter().map(|r| (*r).clone()).collect();
                tx.table_snapshots.insert(name.clone(), rows);
            }
            tx.schema_snapshot = schemas.clone();
            tx.index_snapshot = indexes.clone();
            tx.foreign_key_snapshot = foreign_keys_snapshot();
            tx.active = true;
            println!("Transaction started.");
        }
        Statement::CommitTransaction => {
            if !tx.active {
                println!("Error: No active transaction");
                return;
            }

            for table in tables.values() {
                let _ = table.save();
            }
            save_schemas(schemas);
            save_indexes(indexes);
            save_foreign_keys();
            tx.table_snapshots.clear();
            tx.schema_snapshot.clear();
            tx.index_snapshot.clear();
            tx.foreign_key_snapshot.clear();
            tx.active = false;
            println!("Transaction committed.");
        }
        Statement::RollbackTransaction => {
            if !tx.active {
                println!("Error: No active transaction");
                return;
            }

            // Remove tables created during transaction
            let snapshot_keys: std::collections::HashSet<String> =
                tx.table_snapshots.keys().cloned().collect();
            let current_keys: Vec<String> = tables.keys().cloned().collect();
            for name in current_keys {
                if !snapshot_keys.contains(&name) {
                    let file_path = table_file_for(&name);
                    tables.remove(&name);
                    let _ = std::fs::remove_file(&file_path);
                }
            }

            // Restore tables from snapshot
            for (name, rows) in tx.table_snapshots.iter() {
                let schema = get_schema_for(name, schemas);
                let table = tables
                    .entry(name.clone())
                    .or_insert_with(|| Table::new(table_file_for(name), schema.clone()));
                table.clear();
                for row in rows.iter().cloned() {
                    let _ = table.insert(row);
                }
                let _ = table.save();
            }

            *schemas = tx.schema_snapshot.clone();
            *indexes = tx.index_snapshot.clone();
            for (name, table) in tables.iter_mut() {
                table.clear_secondary_indexes();
                apply_table_indexes(table, name, indexes);
            }
            save_schemas(schemas);
            save_indexes(indexes);
            restore_foreign_keys(tx.foreign_key_snapshot.clone());
            save_foreign_keys();
            tx.table_snapshots.clear();
            tx.schema_snapshot.clear();
            tx.index_snapshot.clear();
            tx.foreign_key_snapshot.clear();
            tx.active = false;
            println!("Transaction rolled back.");
        }
        Statement::Insert { table_name, values } => {
            let actual_table_name = table_name.as_deref().unwrap_or("users").to_lowercase();
            let schema = {
                let table = if let Some(name) = table_name.as_deref() {
                    load_table_by_name(name, tables, schemas, indexes)
                } else {
                    get_default_table(tables, schemas, indexes)
                };
                table.schema().clone()
            };

            // Fill trailing columns from DEFAULT values when fewer values are given
            let mut padded_values: Vec<String> = values.clone();
            if padded_values.len() < schema.len() {
                if let Some((_, _, defaults, _)) = constraints.get(&actual_table_name) {
                    for col in &schema[padded_values.len()..] {
                        match defaults.get(col) {
                            Some(v) => padded_values.push(v.clone()),
                            None => break,
                        }
                    }
                }
            }

            // Check NOT NULL constraints. INSERT cannot write a true NULL, so an
            // empty value or the literal NULL is treated as a violation.
            if let Some((_, _, _, not_null_cols)) = constraints.get(&actual_table_name) {
                for col in not_null_cols {
                    if let Some(idx) = schema.iter().position(|c| c == col) {
                        let violated = match padded_values.get(idx) {
                            Some(v) => v.is_empty() || v.eq_ignore_ascii_case("NULL"),
                            None => true,
                        };
                        if violated {
                            println!("Error: NOT NULL constraint violation on column '{}'", col);
                            return;
                        }
                    }
                }
            }

            // Enforce declared data types on each value
            for (idx, col) in schema.iter().enumerate() {
                if let Some(v) = padded_values.get(idx) {
                    if let Err(e) = check_column_value(&actual_table_name, col, v) {
                        println!("Error: {}", e);
                        return;
                    }
                }
            }

            match Row::from_values(&schema, padded_values) {
                Ok(row) => {
                    // Check constraints if they exist for this table
                    if let Some((pk_opt, unique_cols, _, _)) = constraints.get(&actual_table_name) {
                        let table = if let Some(name) = table_name.as_deref() {
                            load_table_by_name(name, tables, schemas, indexes)
                        } else {
                            get_default_table(tables, schemas, indexes)
                        };
                        // Check PRIMARY KEY uniqueness
                        if let Some(pk_col) = pk_opt {
                            let new_pk_value = row.get_value(pk_col);

                            // Check all existing rows for duplicate primary key
                            for existing_row in table.select_all() {
                                let existing_pk_value = existing_row.get_value(pk_col);
                                if new_pk_value == existing_pk_value {
                                    println!(
                                        "Error: PRIMARY KEY constraint violation on column '{}'",
                                        pk_col
                                    );
                                    return;
                                }
                            }
                        }

                        // Check UNIQUE constraints
                        for unique_col in unique_cols {
                            let new_unique_value = row.get_value(unique_col);

                            // Check all existing rows for duplicate unique value (skip NULL values)
                            if new_unique_value.is_some() {
                                for existing_row in table.select_all() {
                                    let existing_unique_value = existing_row.get_value(unique_col);
                                    if new_unique_value == existing_unique_value {
                                        println!(
                                            "Error: UNIQUE constraint violation on column '{}'",
                                            unique_col
                                        );
                                        return;
                                    }
                                }
                            }
                        }
                    }

                    let row_to_insert = row.clone();
                    if let Err(error) =
                        foreign_key_violation(&actual_table_name, &row_to_insert, tables, schemas, indexes)
                    {
                        println!("Error: {}", error);
                        return;
                    }
                    let table = if let Some(name) = table_name.as_deref() {
                        load_table_by_name(name, tables, schemas, indexes)
                    } else {
                        get_default_table(tables, schemas, indexes)
                    };
                    match table.insert(row_to_insert) {
                        Ok(()) => {
                            if let Err(e) = table.save() {
                                println!("Error saving table: {}", e);
                            } else {
                                println!("Executed.");
                            }
                        }
                        Err(e) => println!("Error: {}", e),
                    }
                }
                Err(e) => println!("Error: {}", e),
            }
        }
        Statement::ShowStats { table_name } => {
            if let Some(tbl_name) = table_name {
                // Show stats for specific table
                let stats_file = format!("stats_{}.json", tbl_name);
                match std::fs::read_to_string(&stats_file) {
                    Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
                        Ok(json) => {
                            println!("Statistics for table: {}", tbl_name);
                            if let Some(row_count) = json.get("row_count") {
                                println!("  Total rows: {}", row_count);
                            }
                            if let Some(serde_json::Value::Object(col_map)) = json.get("columns") {
                                println!("  Columns:");
                                for (col_name, col_stats) in col_map.iter() {
                                    if let serde_json::Value::Object(m) = col_stats {
                                        let null_count = m
                                            .get("null_count")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        let distinct_count = m
                                            .get("distinct_count")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        let min = match m.get("min") {
                                            Some(serde_json::Value::String(s)) => s.as_str(),
                                            _ => "NULL",
                                        };
                                        let max = match m.get("max") {
                                            Some(serde_json::Value::String(s)) => s.as_str(),
                                            _ => "NULL",
                                        };
                                        println!(
                                            "    - {}: nulls={}, distinct={}, min={}, max={}",
                                            col_name, null_count, distinct_count, min, max
                                        );
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            println!("Error: Could not parse stats file for table {}", tbl_name)
                        }
                    },
                    Err(_) => println!(
                        "No stats available for table {}. Run ANALYZE {} first.",
                        tbl_name, tbl_name
                    ),
                }
            } else {
                // Show stats for all tables that have been analyzed
                use std::fs;
                match fs::read_dir(".") {
                    Ok(entries) => {
                        let mut found_any = false;
                        for entry_result in entries {
                            if let Ok(entry) = entry_result {
                                if let Ok(filename) = entry.file_name().into_string() {
                                    if filename.starts_with("stats_") && filename.ends_with(".json")
                                    {
                                        let tbl = filename
                                            .strip_prefix("stats_")
                                            .and_then(|s| s.strip_suffix(".json"))
                                            .unwrap_or(&filename);
                                        if !found_any {
                                            println!("Available statistics:");
                                            found_any = true;
                                        }
                                        println!("  - {}", tbl);
                                    }
                                }
                            }
                        }
                        if !found_any {
                            println!("No statistics available. Run ANALYZE on a table first.");
                        }
                    }
                    Err(_) => println!("Error reading directory."),
                }
            }
        }
        Statement::Analyze { table_name } => {
            // Load the table and schema
            let tbl = load_table_by_name(&table_name, tables, schemas, indexes);
            let schema = get_schema_for(&table_name, schemas);
            let rows = tbl.select_all();

            // Compute basic stats per column: row_count, null_count, distinct_count, min, max
            let mut table_stats: serde_json::Map<String, serde_json::Value> =
                serde_json::Map::new();
            table_stats.insert("row_count".to_string(), serde_json::json!(rows.len()));

            let mut cols: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
            for col in &schema {
                let mut null_count = 0usize;
                let mut distinct = std::collections::HashSet::new();
                let mut min_val: Option<String> = None;
                let mut max_val: Option<String> = None;
                for r in &rows {
                    if let Some(v) = r.get_value(col) {
                        if v.is_empty() {
                            null_count += 1;
                        } else {
                            distinct.insert(v.clone());
                            match &min_val {
                                None => min_val = Some(v.clone()),
                                Some(cur) => {
                                    if &v < cur {
                                        min_val = Some(v.clone())
                                    }
                                }
                            }
                            match &max_val {
                                None => max_val = Some(v.clone()),
                                Some(cur) => {
                                    if &v > cur {
                                        max_val = Some(v.clone())
                                    }
                                }
                            }
                        }
                    } else {
                        null_count += 1;
                    }
                }
                let mut m = serde_json::Map::new();
                m.insert("null_count".to_string(), serde_json::json!(null_count));
                m.insert(
                    "distinct_count".to_string(),
                    serde_json::json!(distinct.len()),
                );
                m.insert("min".to_string(), serde_json::json!(min_val));
                m.insert("max".to_string(), serde_json::json!(max_val));
                cols.insert(col.clone(), serde_json::Value::Object(m));
            }
            table_stats.insert("columns".to_string(), serde_json::Value::Object(cols));

            // Write stats to file stats_<table>.json
            let stats_file = format!("stats_{}.json", table_name);
            if let Ok(json_text) =
                serde_json::to_string_pretty(&serde_json::Value::Object(table_stats.clone()))
            {
                let _ = std::fs::write(&stats_file, json_text);
            }
            // Human-readable summary
            println!("Analysis summary for table: {}", table_name);
            println!("  Rows: {}", rows.len());
            println!("  Columns:");
            if let Some(serde_json::Value::Object(col_map)) = table_stats.get("columns") {
                for col in &schema {
                    if let Some(serde_json::Value::Object(m)) = col_map.get(col) {
                        let null_count = m.get("null_count").and_then(|v| v.as_u64()).unwrap_or(0);
                        let distinct_count = m
                            .get("distinct_count")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let min = match m.get("min") {
                            Some(serde_json::Value::String(s)) => s.as_str(),
                            _ => "NULL",
                        };
                        let max = match m.get("max") {
                            Some(serde_json::Value::String(s)) => s.as_str(),
                            _ => "NULL",
                        };
                        println!(
                            "    - {}: nulls={}, distinct={}, min={}, max={}",
                            col, null_count, distinct_count, min, max
                        );
                    }
                }
            }
            println!(
                "Analyzed table {}. Stats written to {}",
                table_name, stats_file
            );
        }
        Statement::SelectWithCTE {
            cte_name,
            cte_query,
            distinct,
            columns,
            from_table,
            join,
            group_by,
            having,
            order_by,
            limit,
            offset,
        } => {
            let view_key = cte_name.to_lowercase();
            let previous_view = views.insert(view_key.clone(), cte_query);
            execute_statement(
                Statement::Select {
                    distinct,
                    columns,
                    from_table,
                    join,
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                },
                tables,
                schemas,
                views,
                constraints,
                indexes,
                tx,
            );
            match previous_view {
                Some(view_query) => {
                    views.insert(view_key, view_query);
                }
                None => {
                    views.remove(&view_key);
                }
            }
        }
        Statement::SelectWithCTEWhere {
            cte_name,
            cte_query,
            distinct,
            columns,
            from_table,
            join,
            conditions,
            operators,
            group_by,
            having,
            order_by,
            limit,
            offset,
        } => {
            let view_key = cte_name.to_lowercase();
            let previous_view = views.insert(view_key.clone(), cte_query);
            execute_statement(
                Statement::SelectWhere {
                    distinct,
                    columns,
                    from_table,
                    join,
                    conditions,
                    operators,
                    group_by,
                    having,
                    order_by,
                    limit,
                    offset,
                },
                tables,
                schemas,
                views,
                constraints,
                indexes,
                tx,
            );
            match previous_view {
                Some(view_query) => {
                    views.insert(view_key, view_query);
                }
                None => {
                    views.remove(&view_key);
                }
            }
        }
        Statement::Select {
            distinct,
            columns,
            from_table,
            join,
            group_by,
            having,
            order_by,
            limit,
            offset,
            ..
        } => {
            // Check if from_table references a view
            if let Some(ref ft) = from_table {
                let ft_lower = ft.to_lowercase();
                if let Some(view_query) = views.get(&ft_lower) {
                    // Substitute view: execute SELECT from view's query
                    let view_select = format!(
                        "SELECT {} FROM ({}) WHERE 1=1{}{}{}{}",
                        columns
                            .as_ref()
                            .map(|c| c.join(", "))
                            .unwrap_or_else(|| "*".to_string()),
                        view_query,
                        group_by
                            .as_ref()
                            .map(|gb| format!(" GROUP BY {}", gb.join(", ")))
                            .unwrap_or_default(),
                        having
                            .as_ref()
                            .map(|(cond, _)| {
                                let cond_str = cond
                                    .iter()
                                    .map(|(col, op, val)| format!("{} {} {}", col, op, val))
                                    .collect::<Vec<_>>()
                                    .join(" AND ");
                                format!(" HAVING {}", cond_str)
                            })
                            .unwrap_or_default(),
                        order_by
                            .as_ref()
                            .map(|(col, is_asc)| format!(
                                " ORDER BY {} {}",
                                col,
                                if *is_asc { "ASC" } else { "DESC" }
                            ))
                            .unwrap_or_default(),
                        limit.map(|l| format!(" LIMIT {}", l)).unwrap_or_default()
                    );

                    // Execute the substituted query
                    if let PrepareResult::Success(stmt) = prepare_statement(&view_select) {
                        execute_statement(stmt, tables, schemas, views, constraints, indexes, tx);
                    }
                    return;
                }
            }

            // Resolve left (from) table - use registry instead of reloading from file
            let table_name = from_table.as_deref().unwrap_or("users");

            // Get rows from the registry table (which contains in-memory changes)
            let rows = {
                let tbl = load_table_by_name(table_name, tables, schemas, indexes);
                tbl.select_all()
            };

            // Handle JOIN case separately to avoid ownership issues
            if let Some(ref jc) = join {
                let right_schema = get_schema_for(&jc.table, schemas);
                let right_table = Table::new(table_file_for(&jc.table), right_schema);
                let jrows = apply_join(
                    rows,
                    &jc.on_left,
                    &right_table,
                    &jc.on_right,
                    jc.join_type.clone(),
                );
                // Apply ORDER BY for joined rows (supports qualified names)
                let left_table_name = from_table
                    .as_ref()
                    .map(|s| s.to_lowercase())
                    .unwrap_or_else(|| "users".to_string());
                let right_table_name = jc.table.to_lowercase();
                let jrows =
                    apply_joined_sorting(jrows, order_by, &left_table_name, &right_table_name);
                let jrows = apply_joined_offset_limit(jrows, offset, limit);
                // Simple display of joined rows (no aggregates/grouping support yet with joins)
                for jrow in jrows {
                    match &columns {
                        None => {
                            // SELECT * - show all columns from both tables
                            if let (Some(rid), Some(rusername), Some(remail)) =
                                (&jrow.right_id, &jrow.right_username, &jrow.right_email)
                            {
                                println!(
                                    "({}, {}, {} | {}, {}, {})",
                                    jrow.left_id,
                                    jrow.left_username,
                                    jrow.left_email,
                                    rid,
                                    rusername,
                                    remail
                                );
                            } else {
                                println!(
                                    "({}, {}, {} | NULL, NULL, NULL)",
                                    jrow.left_id, jrow.left_username, jrow.left_email
                                );
                            }
                        }
                        Some(cols) => {
                            // Show selected columns with support for qualified names
                            let left_table_name = from_table
                                .as_ref()
                                .map(|s| s.to_lowercase())
                                .unwrap_or_else(|| "users".to_string());
                            let right_table_name = jc.table.to_lowercase();
                            let mut values: Vec<String> = Vec::new();
                            for col in cols.iter() {
                                if let Some(dot_idx) = col.find('.') {
                                    let tbl = col[..dot_idx].to_lowercase();
                                    let col_name = extract_column_name(col);
                                    if tbl == left_table_name {
                                        match col_name {
                                            "id" => values.push(jrow.left_id.to_string()),
                                            "username" => values.push(jrow.left_username.clone()),
                                            "email" => values.push(jrow.left_email.clone()),
                                            other => values.push(format!("NULL({})", other)),
                                        }
                                    } else if tbl == right_table_name {
                                        match col_name {
                                            "id" => values.push(
                                                jrow.right_id
                                                    .map(|v| v.to_string())
                                                    .unwrap_or("NULL".to_string()),
                                            ),
                                            "username" => values.push(
                                                jrow.right_username
                                                    .clone()
                                                    .unwrap_or("NULL".to_string()),
                                            ),
                                            "email" => values.push(
                                                jrow.right_email
                                                    .clone()
                                                    .unwrap_or("NULL".to_string()),
                                            ),
                                            other => values.push(format!("NULL({})", other)),
                                        }
                                    } else {
                                        values.push(format!("NULL({})", col));
                                    }
                                } else {
                                    let col_name = extract_column_name(col);
                                    match col_name {
                                        "id" => values.push(jrow.left_id.to_string()),
                                        "username" => values.push(jrow.left_username.clone()),
                                        "email" => values.push(jrow.left_email.clone()),
                                        other => values.push(format!("NULL({})", other)),
                                    }
                                }
                            }
                            println!("({})", values.join(", "));
                        }
                    }
                }
                println!("Executed.");
                return;
            }

            // No JOIN - handle as before
            let mut rows = rows;

            // Precompute ROW_NUMBER window mappings if requested in columns
            let mut window_map = compute_row_number_map(&rows, &columns);
            let rank_map = compute_rank_map(&rows, &columns);
            window_map.extend(rank_map);
            let dense_map = compute_dense_rank_map(&rows, &columns);
            window_map.extend(dense_map);
            let first_value_map = compute_first_value_map(&rows, &columns);
            window_map.extend(first_value_map);
            let last_value_map = compute_last_value_map(&rows, &columns);
            window_map.extend(last_value_map);
            let lead_map = compute_lead_map(&rows, &columns);
            window_map.extend(lead_map);
            let lag_map = compute_lag_map(&rows, &columns);
            window_map.extend(lag_map);

            // Check if columns contain any aggregates
            let has_aggregates = match &columns {
                Some(cols) => cols.iter().any(|c| {
                    c.starts_with("count(")
                        || c.starts_with("sum(")
                        || c.starts_with("avg(")
                        || c.starts_with("min(")
                        || c.starts_with("max(")
                }),
                None => false,
            };

            // Handle aggregates (with or without GROUP BY)
            if has_aggregates {
                if let Some(ref group_cols) = group_by {
                    // GROUP BY with aggregates
                    let table_schema = get_schema_for(table_name, schemas);

                    // Parse columns for aggregates (these may include regular columns)
                    let agg_cols: Vec<AggregateColumn> = match &columns {
                        Some(cols) => cols
                            .iter()
                            .map(|c| AggregateColumn::from_col_string(c))
                            .collect(),
                        None => vec![],
                    };

                    // Handle ROLLUP encoded by parser as single-element vec starting with "ROLLUP:"
                    let mut result_rows: Vec<Vec<String>> = Vec::new();
                    if group_cols.len() == 1 && group_cols[0].starts_with("ROLLUP:") {
                        // decode base columns
                        let base = group_cols[0].strip_prefix("ROLLUP:").unwrap_or("");
                        let base_cols: Vec<String> = if base.is_empty() {
                            Vec::new()
                        } else {
                            base.split(',').map(|s| s.to_string()).collect()
                        };

                        // Generate grouping sets: full, then drop last, ... down to empty
                        for k in (0..=base_cols.len()).rev() {
                            let grouping_set = base_cols[..k].to_vec();
                            let groups =
                                group_rows_by_columns(rows.clone(), &grouping_set, &table_schema);
                            for (_key, group_rows) in groups {
                                // Build output values: for regular (non-aggregate) columns that are grouping
                                // columns but not present in this grouping_set, emit NULL per ROLLUP semantics.
                                let mut values: Vec<String> = Vec::new();
                                for agg in &agg_cols {
                                    match agg {
                                        AggregateColumn::Regular(col) => {
                                            if grouping_set.iter().any(|c| c == col) {
                                                values.push(compute_aggregate(
                                                    agg,
                                                    &group_rows,
                                                    &table_schema,
                                                ));
                                            } else {
                                                values.push("NULL".to_string());
                                            }
                                        }
                                        _ => {
                                            values.push(compute_aggregate(
                                                agg,
                                                &group_rows,
                                                &table_schema,
                                            ));
                                        }
                                    }
                                }
                                if passes_having_filter(&having, &agg_cols, &values) {
                                    result_rows.push(values);
                                }
                            }
                        }
                    } else {
                        // Regular GROUP BY
                        let groups = group_rows_by_columns(rows.clone(), group_cols, &table_schema);
                        for (_key, group_rows) in groups {
                            let mut values = Vec::new();
                            for agg in &agg_cols {
                                values.push(compute_aggregate(agg, &group_rows, &table_schema));
                            }
                            if passes_having_filter(&having, &agg_cols, &values) {
                                result_rows.push(values);
                            }
                        }
                    }

                    // Sort aggregate results by ORDER BY, then apply LIMIT/OFFSET
                    result_rows = apply_sorting_to_aggregates(result_rows, order_by, &agg_cols);

                    // Apply LIMIT/OFFSET to aggregate results
                    let start = offset.unwrap_or(0) as usize;
                    let end = if let Some(lim) = limit {
                        start + lim as usize
                    } else {
                        result_rows.len()
                    };
                    result_rows = result_rows
                        .into_iter()
                        .skip(start)
                        .take(end.saturating_sub(start))
                        .collect();

                    // Display results
                    for values in result_rows {
                        println!("({})", values.join(", "));
                    }
                } else {
                    // Aggregates without GROUP BY - compute over all rows
                    rows = apply_sorting(rows, order_by);
                    rows = apply_distinct(rows, distinct);
                    rows = apply_offset_limit(rows, offset, limit);

                    // Parse columns for aggregates
                    let agg_cols: Vec<AggregateColumn> = match &columns {
                        Some(cols) => cols
                            .iter()
                            .map(|c| AggregateColumn::from_col_string(c))
                            .collect(),
                        None => vec![],
                    };

                    // Compute aggregates over all rows
                    let table_schema = get_schema_for(table_name, schemas);
                    let mut values = Vec::new();
                    for agg in &agg_cols {
                        values.push(compute_aggregate(agg, &rows, &table_schema));
                    }
                    println!("({})", values.join(", "));
                }
                println!("Executed.");
            } else {
                // Regular SELECT without aggregates
                rows = apply_sorting(rows, order_by);
                rows = apply_distinct(rows, distinct);
                rows = apply_offset_limit(rows, offset, limit);

                let table_schema = get_schema_for(table_name, schemas);
                for row in rows {
                    match &columns {
                        None => {
                            // Print all columns from schema
                            let values: Vec<String> = table_schema
                                .iter()
                                .map(|col| row.get_value(col).unwrap_or_else(|| "NULL".to_string()))
                                .collect();
                            println!("({})", values.join(", "));
                        }
                        Some(cols) => {
                            let mut values: Vec<String> = Vec::new();
                            for col in cols.iter() {
                                if col.starts_with("__row_number__:")
                                    || col.starts_with("__rank__:")
                                    || col.starts_with("__dense_rank__:")
                                    || col.starts_with("__lead__:")
                                    || col.starts_with("__lag__:")
                                {
                                    if let Some(col_map) = window_map.get(col) {
                                        values.push(
                                            col_map
                                                .get(&row.id)
                                                .cloned()
                                                .unwrap_or_else(|| "NULL".to_string()),
                                        );
                                    } else {
                                        values.push("NULL".to_string());
                                    }
                                } else {
                                    values.push(
                                        row.eval_col(col)
                                            .unwrap_or_else(|| format!("NULL({})", col)),
                                    );
                                }
                            }
                            println!("({})", values.join(", "));
                        }
                    }
                }
                println!("Executed.");
            }
        }
        Statement::SelectWhere {
            distinct,
            columns,
            from_table,
            join,
            conditions,
            operators,
            group_by,
            having,
            order_by,
            limit,
            offset,
            ..
        } => {
            // Check if from_table references a view
            if let Some(ref ft) = from_table {
                let ft_lower = ft.to_lowercase();
                if let Some(view_query) = views.get(&ft_lower) {
                    // Build WHERE clause from conditions
                    let where_clause = build_where_clause(&conditions, &operators);

                    // Substitute view: execute SELECT WHERE from view's query
                    let view_select = format!(
                        "SELECT {} FROM ({}) WHERE {}{}{}{}{}",
                        columns
                            .as_ref()
                            .map(|c| c.join(", "))
                            .unwrap_or_else(|| "*".to_string()),
                        view_query,
                        where_clause,
                        group_by
                            .as_ref()
                            .map(|gb| format!(" GROUP BY {}", gb.join(", ")))
                            .unwrap_or_default(),
                        having
                            .as_ref()
                            .map(|(cond, _)| {
                                let cond_str = cond
                                    .iter()
                                    .map(|(col, op, val)| format!("{} {} {}", col, op, val))
                                    .collect::<Vec<_>>()
                                    .join(" AND ");
                                format!(" HAVING {}", cond_str)
                            })
                            .unwrap_or_default(),
                        order_by
                            .as_ref()
                            .map(|(col, is_asc)| format!(
                                " ORDER BY {} {}",
                                col,
                                if *is_asc { "ASC" } else { "DESC" }
                            ))
                            .unwrap_or_default(),
                        limit.map(|l| format!(" LIMIT {}", l)).unwrap_or_default()
                    );

                    // Execute the substituted query
                    if let PrepareResult::Success(stmt) = prepare_statement(&view_select) {
                        execute_statement(stmt, tables, schemas, views, constraints, indexes, tx);
                    }
                    return;
                }
            }

            // Resolve left (from) table - use registry instead of reloading from file
            let table_name = from_table.as_deref().unwrap_or("users");

            let resolved_conditions = match resolve_in_subqueries(&conditions, tables, schemas, indexes) {
                Ok(resolved) => resolved,
                Err(e) => {
                    println!("Error: {}", e);
                    return;
                }
            };

            let select_result = {
                let tbl = load_table_by_name(table_name, tables, schemas, indexes);

                // A single non-numeric equality can be answered from the leftmost
                // column of a CREATE INDEX. Numeric equality stays a scan so
                // "10" and "10.0" still match. Joins keep the full row set.
                let indexed = if resolved_conditions.len() == 1 && operators.is_empty() {
                    let (col, op, val) = &resolved_conditions[0];
                    let bare = extract_column_name(col);
                    if op == "=" {
                        find_index_for(table_name, bare, indexes).map(|idx_name| {
                            record_index_use(idx_name);
                            join.is_none() && val.parse::<f64>().is_err() && !bare.contains('(')
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };

                if indexed == Some(true) {
                    let (col, _, val) = &resolved_conditions[0];
                    tbl.select_where(extract_column_name(col), "=", val)
                } else {
                    tbl.select_where_complex(&resolved_conditions, &operators)
                }
            };

            match select_result {
                Ok(rows) => {
                    // Handle JOIN case separately to avoid ownership issues
                    if let Some(ref jc) = join {
                        let right_schema = get_schema_for(&jc.table, schemas);
                        let right_table = Table::new(table_file_for(&jc.table), right_schema);
                        let jrows = apply_join(
                            rows,
                            &jc.on_left,
                            &right_table,
                            &jc.on_right,
                            jc.join_type.clone(),
                        );

                        // Apply WHERE filters across joined rows, supporting qualified names
                        let left_table_name = from_table
                            .as_ref()
                            .map(|s| s.to_lowercase())
                            .unwrap_or_else(|| "users".to_string());
                        let right_table_name = jc.table.to_lowercase();
                        let jrows = if !resolved_conditions.is_empty() {
                            filter_joined_rows(
                                jrows,
                                &resolved_conditions,
                                &operators,
                                &left_table_name,
                                &right_table_name,
                            )
                        } else {
                            jrows
                        };

                        // Apply ORDER BY for joined rows (supports qualified names)
                        let jrows = apply_joined_sorting(
                            jrows,
                            order_by,
                            &left_table_name,
                            &right_table_name,
                        );
                        let jrows = apply_joined_offset_limit(jrows, offset, limit);

                        // Display joined results
                        for jrow in jrows {
                            match &columns {
                                None => {
                                    if let (Some(rid), Some(rusername), Some(remail)) =
                                        (&jrow.right_id, &jrow.right_username, &jrow.right_email)
                                    {
                                        println!(
                                            "({}, {}, {} | {}, {}, {})",
                                            jrow.left_id,
                                            jrow.left_username,
                                            jrow.left_email,
                                            rid,
                                            rusername,
                                            remail
                                        );
                                    } else {
                                        println!(
                                            "({}, {}, {} | NULL, NULL, NULL)",
                                            jrow.left_id, jrow.left_username, jrow.left_email
                                        );
                                    }
                                }
                                Some(cols) => {
                                    // Show selected columns with support for qualified names
                                    let left_table_name = from_table
                                        .as_ref()
                                        .map(|s| s.to_lowercase())
                                        .unwrap_or_else(|| "users".to_string());
                                    let right_table_name = jc.table.to_lowercase();
                                    let mut values: Vec<String> = Vec::new();
                                    for col in cols.iter() {
                                        if let Some(dot_idx) = col.find('.') {
                                            let tbl = col[..dot_idx].to_lowercase();
                                            let col_name = extract_column_name(col);
                                            if tbl == left_table_name {
                                                match col_name {
                                                    "id" => values.push(jrow.left_id.to_string()),
                                                    "username" => {
                                                        values.push(jrow.left_username.clone())
                                                    }
                                                    "email" => values.push(jrow.left_email.clone()),
                                                    other => {
                                                        values.push(format!("NULL({})", other))
                                                    }
                                                }
                                            } else if tbl == right_table_name {
                                                match col_name {
                                                    "id" => values.push(
                                                        jrow.right_id
                                                            .map(|v| v.to_string())
                                                            .unwrap_or("NULL".to_string()),
                                                    ),
                                                    "username" => values.push(
                                                        jrow.right_username
                                                            .clone()
                                                            .unwrap_or("NULL".to_string()),
                                                    ),
                                                    "email" => values.push(
                                                        jrow.right_email
                                                            .clone()
                                                            .unwrap_or("NULL".to_string()),
                                                    ),
                                                    other => {
                                                        values.push(format!("NULL({})", other))
                                                    }
                                                }
                                            } else {
                                                values.push(format!("NULL({})", col));
                                            }
                                        } else {
                                            let col_name = extract_column_name(col);
                                            match col_name {
                                                "id" => values.push(jrow.left_id.to_string()),
                                                "username" => {
                                                    values.push(jrow.left_username.clone())
                                                }
                                                "email" => values.push(jrow.left_email.clone()),
                                                other => values.push(format!("NULL({})", other)),
                                            }
                                        }
                                    }
                                    println!("({})", values.join(", "));
                                }
                            }
                        }
                        println!("Executed.");
                        return;
                    }

                    // No JOIN - handle as before
                    let mut rows = rows;

                    // Precompute ROW_NUMBER window mappings if requested in columns
                    let mut window_map = compute_row_number_map(&rows, &columns);
                    let rank_map = compute_rank_map(&rows, &columns);
                    window_map.extend(rank_map);
                    let dense_map = compute_dense_rank_map(&rows, &columns);
                    window_map.extend(dense_map);
                    let first_value_map = compute_first_value_map(&rows, &columns);
                    window_map.extend(first_value_map);
                    let last_value_map = compute_last_value_map(&rows, &columns);
                    window_map.extend(last_value_map);
                    let lead_map = compute_lead_map(&rows, &columns);
                    window_map.extend(lead_map);
                    let lag_map = compute_lag_map(&rows, &columns);
                    window_map.extend(lag_map);
                    // Check if columns contain any aggregates
                    let has_aggregates = match &columns {
                        Some(cols) => cols.iter().any(|c| {
                            c.starts_with("count(")
                                || c.starts_with("sum(")
                                || c.starts_with("avg(")
                                || c.starts_with("min(")
                                || c.starts_with("max(")
                        }),
                        None => false,
                    };

                    // Handle aggregates (with or without GROUP BY)
                    if has_aggregates {
                        if let Some(ref group_cols) = group_by {
                            // GROUP BY with aggregates
                            let table_schema = get_schema_for(table_name, schemas);
                            let groups = group_rows_by_columns(rows, group_cols, &table_schema);

                            // Parse columns for aggregates
                            let agg_cols: Vec<AggregateColumn> = match &columns {
                                Some(cols) => cols
                                    .iter()
                                    .map(|c| AggregateColumn::from_col_string(c))
                                    .collect(),
                                None => vec![],
                            };

                            // Compute aggregate results
                            let mut result_rows = Vec::new();
                            for (_, group_rows) in groups {
                                let mut values = Vec::new();
                                for agg in &agg_cols {
                                    values.push(compute_aggregate(agg, &group_rows, &table_schema));
                                }

                                // Apply HAVING filter
                                if passes_having_filter(&having, &agg_cols, &values) {
                                    result_rows.push(values);
                                }
                            }

                            // Sort aggregate results by ORDER BY, then apply LIMIT/OFFSET
                            result_rows =
                                apply_sorting_to_aggregates(result_rows, order_by, &agg_cols);

                            // Apply LIMIT/OFFSET to aggregate results
                            let start = offset.unwrap_or(0) as usize;
                            let end = if let Some(lim) = limit {
                                start + lim as usize
                            } else {
                                result_rows.len()
                            };
                            result_rows = result_rows
                                .into_iter()
                                .skip(start)
                                .take(end.saturating_sub(start))
                                .collect();

                            // Display results
                            for values in result_rows {
                                println!("({})", values.join(", "));
                            }
                        } else {
                            // Aggregates without GROUP BY - compute over all filtered rows
                            rows = apply_sorting(rows, order_by);
                            rows = apply_distinct(rows, distinct);
                            rows = apply_offset_limit(rows, offset, limit);

                            // Parse columns for aggregates
                            let agg_cols: Vec<AggregateColumn> = match &columns {
                                Some(cols) => cols
                                    .iter()
                                    .map(|c| AggregateColumn::from_col_string(c))
                                    .collect(),
                                None => vec![],
                            };

                            // Compute aggregates over filtered rows
                            let table_schema = get_schema_for(table_name, schemas);
                            let mut values = Vec::new();
                            for agg in &agg_cols {
                                values.push(compute_aggregate(agg, &rows, &table_schema));
                            }
                            println!("({})", values.join(", "));
                        }
                        println!("Executed.");
                    } else {
                        // Regular SELECT WHERE without aggregates
                        rows = apply_sorting(rows, order_by);
                        rows = apply_distinct(rows, distinct);
                        rows = apply_offset_limit(rows, offset, limit);

                        let table_schema = get_schema_for(table_name, schemas);
                        for row in rows {
                            match &columns {
                                None => {
                                    // Print all columns from schema
                                    let values: Vec<String> = table_schema
                                        .iter()
                                        .map(|col| {
                                            row.get_value(col).unwrap_or_else(|| "NULL".to_string())
                                        })
                                        .collect();
                                    println!("({})", values.join(", "));
                                }
                                Some(cols) => {
                                    let mut values = Vec::new();
                                    for col in cols {
                                        if col.starts_with("__row_number__:")
                                            || col.starts_with("__rank__:")
                                            || col.starts_with("__dense_rank__:")
                                            || col.starts_with("__lead__:")
                                            || col.starts_with("__lag__:")
                                        {
                                            if let Some(col_map) = window_map.get(col) {
                                                values.push(
                                                    col_map
                                                        .get(&row.id)
                                                        .cloned()
                                                        .unwrap_or_else(|| "NULL".to_string()),
                                                );
                                            } else {
                                                values.push("NULL".to_string());
                                            }
                                        } else {
                                            values.push(
                                                row.eval_col(col)
                                                    .unwrap_or_else(|| format!("NULL({})", col)),
                                            );
                                        }
                                    }
                                    println!("({})", values.join(", "));
                                }
                            }
                        }
                        println!("Executed.");
                    }
                }
                Err(e) => println!("Error: {}", e),
            }
        }
        Statement::Update {
            table_name,
            id,
            assignments,
        } => {
            let constraint_key = table_name.as_deref().unwrap_or("users").to_lowercase();
            // Reject assignments that would violate NOT NULL (empty value or literal NULL)
            if let Some((_, _, _, not_null_cols)) = constraints.get(&constraint_key) {
                for (column, value) in &assignments {
                    if not_null_cols.iter().any(|c| c == column)
                        && (value.is_empty() || value.eq_ignore_ascii_case("NULL"))
                    {
                        println!(
                            "Error: NOT NULL constraint violation on column '{}'",
                            column
                        );
                        return;
                    }
                }
            }
            // Enforce declared data types on assigned values
            for (column, value) in &assignments {
                if let Err(e) = check_column_value(&constraint_key, column, value) {
                    println!("Error: {}", e);
                    return;
                }
            }
            let existing_row = {
                let table = match table_name.as_deref() {
                    Some(name) => load_table_by_name(name, tables, schemas, indexes),
                    None => get_default_table(tables, schemas, indexes),
                };
                table
                    .select_all()
                    .into_iter()
                    .find(|row| row.id == id)
                    .cloned()
            };
            if let Some(existing_row) = existing_row.as_ref() {
                for (column, value) in &assignments {
                    let Some(old_value) = existing_row.get_value(column) else {
                        continue;
                    };
                    if !foreign_key_values_match(&old_value, value) {
                        if let Err(error) = referenced_value_in_use(
                            &constraint_key,
                            column,
                            &old_value,
                            tables,
                            schemas,
                            indexes,
                        ) {
                            println!("Error: {}", error);
                            return;
                        }
                    }
                }
                let mut probe = existing_row.clone();
                for (column, value) in &assignments {
                    probe = row_with_column(&probe, column, value);
                }
                if let Err(error) =
                    foreign_key_violation(&constraint_key, &probe, tables, schemas, indexes)
                {
                    println!("Error: {}", error);
                    return;
                }
            }
            let table = match table_name {
                Some(name) => load_table_by_name(&name, tables, schemas, indexes),
                None => get_default_table(tables, schemas, indexes),
            };
            let mut update_err: Option<String> = None;
            for (column, value) in &assignments {
                if let Err(e) = table.update(id, column, value) {
                    update_err = Some(e);
                    break;
                }
            }
            match update_err {
                Some(e) => println!("Error: {}", e),
                None => {
                    if let Err(e) = table.save() {
                        println!("Error saving table: {}", e);
                    } else {
                        println!("Executed.");
                    }
                }
            }
        }
        Statement::Delete { table_name, id } => {
            let delete_table = table_name.as_deref().unwrap_or("users").to_lowercase();
            let doomed = {
                let table = match table_name.as_deref() {
                    Some(name) => load_table_by_name(name, tables, schemas, indexes),
                    None => get_default_table(tables, schemas, indexes),
                };
                table
                    .select_all()
                    .into_iter()
                    .filter(|row| row.id == id)
                    .cloned()
                    .collect::<Vec<_>>()
            };
            if let Err(error) =
                delete_violates_foreign_key(&delete_table, &doomed, tables, schemas, indexes)
            {
                println!("Error: {}", error);
                return;
            }
            let table = match table_name {
                Some(name) => load_table_by_name(&name, tables, schemas, indexes),
                None => get_default_table(tables, schemas, indexes),
            };
            match table.delete(id) {
                Ok(()) => {
                    if let Err(e) = table.save() {
                        println!("Error saving table: {}", e);
                    } else {
                        println!("Executed.");
                    }
                }
                Err(e) => println!("Error: {}", e),
            }
        }
        Statement::DeleteWhere {
            table_name,
            column,
            value,
        } => {
            let delete_table = table_name.as_deref().unwrap_or("users").to_lowercase();
            let doomed = {
                let table = match table_name.as_deref() {
                    Some(name) => load_table_by_name(name, tables, schemas, indexes),
                    None => get_default_table(tables, schemas, indexes),
                };
                table
                    .select_where(&column, "=", &value)
                    .unwrap_or_default()
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()
            };
            if let Err(error) =
                delete_violates_foreign_key(&delete_table, &doomed, tables, schemas, indexes)
            {
                println!("Error: {}", error);
                return;
            }
            let table = match table_name {
                Some(name) => load_table_by_name(&name, tables, schemas, indexes),
                None => get_default_table(tables, schemas, indexes),
            };
            match table.delete_where(&column, &value) {
                Ok(count) => {
                    if let Err(e) = table.save() {
                        println!("Error saving table: {}", e);
                    } else {
                        println!("Deleted {} rows.", count);
                    }
                }
                Err(e) => println!("Error: {}", e),
            }
        }
        Statement::DeleteAll => {
            let doomed = {
                let table = get_default_table(tables, schemas, indexes);
                table.select_all().iter().cloned().cloned().collect::<Vec<_>>()
            };
            if let Err(error) =
                delete_violates_foreign_key("users", &doomed, tables, schemas, indexes)
            {
                println!("Error: {}", error);
                return;
            }
            // Get the default table (users) for backward compatibility
            let schema = get_schema_for("users", schemas);
            let table = tables
                .entry("users".to_string())
                .or_insert_with(|| Table::new(table_file_for("users"), schema));
            let count = table.clear();
            if let Err(e) = table.save() {
                println!("Error saving table: {}", e);
            } else {
                println!("Deleted {} rows.", count);
            }
        }
        Statement::CreateTable {
            table_name,
            columns,
            primary_key,
            unique_columns,
            column_defaults,
            not_null_columns,
            column_types,
            foreign_keys,
        } => {
            let table_name_lower = table_name.to_lowercase();

            // Check if table already exists in registry
            if tables.contains_key(&table_name_lower) {
                println!("Error: Table '{}' already exists", table_name);
                return;
            }

            // Validate PRIMARY KEY column exists
            if let Some(ref pk) = primary_key {
                if !columns.contains(pk) {
                    println!("Error: PRIMARY KEY column '{}' does not exist in table", pk);
                    return;
                }
            }

            // Validate UNIQUE columns exist
            for uc in &unique_columns {
                if !columns.contains(uc) {
                    println!("Error: UNIQUE column '{}' does not exist in table", uc);
                    return;
                }
            }

            for (column, ref_table, ref_column) in &foreign_keys {
                if !columns.iter().any(|existing| existing.eq_ignore_ascii_case(column)) {
                    println!(
                        "Error: FOREIGN KEY column '{}' does not exist in table '{}'",
                        column, table_name
                    );
                    return;
                }
                let ref_table_lower = ref_table.to_lowercase();
                if ref_table_lower != table_name_lower
                    && !schemas.contains_key(&ref_table_lower)
                    && !tables.contains_key(&ref_table_lower)
                {
                    println!("Error: Referenced table '{}' does not exist", ref_table);
                    return;
                }
                let ref_columns = if ref_table_lower == table_name_lower {
                    columns.clone()
                } else {
                    schemas
                        .get(&ref_table_lower)
                        .cloned()
                        .or_else(|| tables.get(&ref_table_lower).map(|table| table.schema().clone()))
                        .unwrap_or_default()
                };
                if !ref_columns
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(ref_column))
                {
                    println!(
                        "Error: Referenced column '{}' does not exist on '{}'",
                        ref_column, ref_table
                    );
                    return;
                }
            }

            // Remove existing file if it exists (to start fresh)
            let file_path = table_file_for(&table_name_lower);
            if std::path::Path::new(&file_path).exists() {
                if let Err(e) = std::fs::remove_file(&file_path) {
                    eprintln!(
                        "Warning: Could not remove existing table file '{}': {}",
                        file_path, e
                    );
                }
            }

            // Create new empty table
            let new_table = Table::new(file_path, columns.clone());

            // Store table in registry
            tables.insert(table_name_lower.clone(), new_table);

            schemas.insert(table_name_lower.clone(), columns.clone());

            // Store constraints, column DEFAULT values, and NOT NULL columns
            let defaults_map: HashMap<String, String> = column_defaults.iter().cloned().collect();
            constraints.insert(
                table_name_lower.clone(),
                (
                    primary_key.clone(),
                    unique_columns.clone(),
                    defaults_map,
                    not_null_columns.clone(),
                ),
            );

            // Record declared column types (table with no typed columns has no entry)
            if column_types.is_empty() {
                COLUMN_TYPES.with(|t| t.borrow_mut().remove(&table_name_lower));
            } else {
                let typed: HashMap<String, String> = column_types.iter().cloned().collect();
                COLUMN_TYPES.with(|t| t.borrow_mut().insert(table_name_lower.clone(), typed));
            }

            let stored_keys: Vec<ForeignKey> = foreign_keys
                .iter()
                .map(|(column, ref_table, ref_column)| ForeignKey {
                    column: column.to_lowercase(),
                    ref_table: ref_table.to_lowercase(),
                    ref_column: ref_column.to_lowercase(),
                })
                .collect();
            if stored_keys.is_empty() {
                FOREIGN_KEYS.with(|keys| keys.borrow_mut().remove(&table_name_lower));
            } else {
                FOREIGN_KEYS.with(|keys| {
                    keys.borrow_mut().insert(table_name_lower.clone(), stored_keys);
                });
            }

            if !tx.active {
                save_schemas(schemas);
                save_defaults(constraints);
                save_not_null(constraints);
                save_metadata(constraints);
                save_column_types();
                save_foreign_keys();
            }

            println!(
                "Table '{}' created with columns: {}",
                table_name,
                columns.join(", ")
            );

            if let Some(ref pk) = primary_key {
                println!("  PRIMARY KEY: {}", pk);
            }
            if !unique_columns.is_empty() {
                println!("  UNIQUE: {}", unique_columns.join(", "));
            }
            for (column, ref_table, ref_column) in &foreign_keys {
                println!(
                    "  FOREIGN KEY: {} REFERENCES {}({})",
                    column, ref_table, ref_column
                );
            }
        }
        Statement::AlterTableRename {
            table_name,
            new_name,
        } => {
            let old_name = table_name.to_lowercase();
            let new_name_lower = new_name.to_lowercase();

            if old_name == "users" {
                println!("Error: Cannot rename default table 'users'");
                return;
            }

            if !tables.contains_key(&old_name) {
                println!("Error: Table '{}' does not exist", table_name);
                return;
            }

            if tables.contains_key(&new_name_lower) {
                println!("Error: Table '{}' already exists", new_name);
                return;
            }

            let old_rows: Vec<Row> = if let Some(table) = tables.get(&old_name) {
                table.select_all().iter().map(|r| (*r).clone()).collect()
            } else {
                println!("Error: Table '{}' does not exist", table_name);
                return;
            };

            let old_file = table_file_for(&old_name);
            let new_file = table_file_for(&new_name_lower);
            let _ = std::fs::remove_file(&new_file);

            let schema = get_schema_for(&old_name, schemas);
            let mut new_table = Table::new(new_file.clone(), schema);
            for row in old_rows {
                let _ = new_table.insert(row);
            }
            let _ = new_table.save();

            tables.remove(&old_name);
            tables.insert(new_name_lower.clone(), new_table);
            let _ = std::fs::remove_file(&old_file);

            if let Some(cols) = schemas.remove(&old_name) {
                schemas.insert(new_name_lower.clone(), cols);
            }
            if let Some(entry) = constraints.remove(&old_name) {
                constraints.insert(new_name_lower.clone(), entry);
            }
            COLUMN_TYPES.with(|t| {
                let mut t = t.borrow_mut();
                if let Some(entry) = t.remove(&old_name) {
                    t.insert(new_name_lower.clone(), entry);
                }
            });
            FOREIGN_KEYS.with(|keys| {
                let mut keys = keys.borrow_mut();
                if let Some(entry) = keys.remove(&old_name) {
                    keys.insert(new_name_lower.clone(), entry);
                }
                for foreign_keys in keys.values_mut() {
                    for foreign_key in foreign_keys {
                        if foreign_key.ref_table == old_name {
                            foreign_key.ref_table = new_name_lower.clone();
                        }
                    }
                }
            });
            if !tx.active {
                save_schemas(schemas);
                save_defaults(constraints);
                save_not_null(constraints);
                save_metadata(constraints);
                save_column_types();
            }

            println!("Table '{}' renamed to '{}'", table_name, new_name);
        }
        Statement::AlterTableAddColumn { table_name, column } => {
            let table_name_lower = table_name.to_lowercase();
            if !tables.contains_key(&table_name_lower) {
                println!("Error: Table '{}' does not exist", table_name);
                return;
            }

            let cols = schemas.entry(table_name_lower.clone()).or_default();
            if cols.iter().any(|c| c.eq_ignore_ascii_case(&column)) {
                println!("Error: Column '{}' already exists", column);
                return;
            }
            cols.push(column.clone());
            if !tx.active {
                save_schemas(schemas);
            }
            println!(
                "Column '{}' added to table '{}' (metadata only)",
                column, table_name
            );
        }
        Statement::AlterTableDropColumn { table_name, column } => {
            let table_name_lower = table_name.to_lowercase();
            if !tables.contains_key(&table_name_lower) {
                println!("Error: Table '{}' does not exist", table_name);
                return;
            }

            let column_used_by_foreign_key = FOREIGN_KEYS.with(|keys| {
                keys.borrow().iter().any(|(table, foreign_keys)| {
                    foreign_keys.iter().any(|foreign_key| {
                        (table == &table_name_lower
                            && foreign_key.column.eq_ignore_ascii_case(&column))
                            || (foreign_key.ref_table == table_name_lower
                                && foreign_key.ref_column.eq_ignore_ascii_case(&column))
                    })
                })
            });
            if column_used_by_foreign_key {
                println!(
                    "Error: Column '{}' is used by a foreign key",
                    column
                );
                return;
            }

            if let Some(cols) = schemas.get_mut(&table_name_lower) {
                let before = cols.len();
                cols.retain(|c| !c.eq_ignore_ascii_case(&column));
                if cols.len() == before {
                    println!("Error: Column '{}' does not exist", column);
                    return;
                }
                indexes.retain(|_, (indexed_table, indexed_columns)| {
                    !(indexed_table == &table_name_lower
                        && indexed_columns
                            .iter()
                            .any(|indexed| indexed.eq_ignore_ascii_case(&column)))
                });
                if let Some(table) = tables.get_mut(&table_name_lower) {
                    table.clear_secondary_indexes();
                    apply_table_indexes(table, &table_name_lower, indexes);
                }
                if !tx.active {
                    save_schemas(schemas);
                    save_indexes(indexes);
                }
                println!(
                    "Column '{}' dropped from table '{}' (metadata only)",
                    column, table_name
                );
            } else {
                println!("Error: No schema found for table '{}'", table_name);
            }
        }
        Statement::DropTable { table_name } => {
            let table_name_lower = table_name.to_lowercase();

            // Check if table exists
            if !tables.contains_key(&table_name_lower) {
                println!("Error: Table '{}' does not exist", table_name);
                return;
            }

            // Don't allow dropping the default users table
            if table_name_lower == "users" {
                println!("Error: Cannot drop default table 'users'");
                return;
            }

            let referenced = FOREIGN_KEYS.with(|keys| {
                keys.borrow().iter().find_map(|(child, foreign_keys)| {
                    foreign_keys.iter().find_map(|foreign_key| {
                        if foreign_key.ref_table == table_name_lower && child != &table_name_lower {
                            Some((child.clone(), foreign_key.column.clone()))
                        } else {
                            None
                        }
                    })
                })
            });
            if let Some((child, column)) = referenced {
                println!(
                    "Error: Table '{}' is referenced by foreign key {}.{}",
                    table_name, child, column
                );
                return;
            }

            // Remove table from registry
            tables.remove(&table_name_lower);

            // Optionally delete the JSON file
            let file_path = table_file_for(&table_name_lower);
            if std::path::Path::new(&file_path).exists() {
                if let Err(e) = std::fs::remove_file(&file_path) {
                    println!(
                        "Warning: Could not delete table file '{}': {}",
                        file_path, e
                    );
                }
            }

            schemas.remove(&table_name_lower);

            // Remove constraints for this table
            constraints.remove(&table_name_lower);

            // Remove all indexes for this table
            indexes.retain(|_, (tbl, _)| tbl != &table_name_lower);

            COLUMN_TYPES.with(|t| t.borrow_mut().remove(&table_name_lower));
            FOREIGN_KEYS.with(|keys| keys.borrow_mut().remove(&table_name_lower));

            if !tx.active {
                save_schemas(schemas);
                save_defaults(constraints);
                save_not_null(constraints);
                save_metadata(constraints);
                save_column_types();
                save_indexes(indexes);
                save_foreign_keys();
            }

            println!("Table '{}' dropped", table_name);
        }
        Statement::CreateView {
            view_name,
            select_query,
        } => {
            let view_name_lower = view_name.to_lowercase();

            // Validate SELECT query by trying to parse it
            match parser::parse_select(&select_query) {
                Ok(_) => {
                    // Store the view definition
                    views.insert(view_name_lower.clone(), select_query.clone());
                    println!("View '{}' created", view_name);
                }
                Err(e) => {
                    println!("Error: Invalid SELECT query for view: {}", e);
                }
            }
        }
        Statement::Export { path } => {
            let mut names: Vec<String> = tables.keys().cloned().collect();
            names.sort();
            let mut out = String::new();
            let mut row_count = 0usize;
            for name in &names {
                let table = match tables.get(name) {
                    Some(table) => table,
                    None => continue,
                };
                let columns: Vec<String> = table.schema().clone();
                let (pk, uniques, defaults, not_nulls) = match constraints.get(name) {
                    Some(c) => c.clone(),
                    None => (None, Vec::new(), HashMap::new(), Vec::new()),
                };
                let types = COLUMN_TYPES
                    .with(|t| t.borrow().get(name).cloned())
                    .unwrap_or_default();
                let mut defs = Vec::new();
                for col in &columns {
                    let mut def = col.clone();
                    if let Some(ty) = types.get(col) {
                        def.push_str(&format!(" {}", ty));
                    }
                    if let Some(value) = defaults.get(col) {
                        match dump_literal(value) {
                            Ok(lit) => def.push_str(&format!(" DEFAULT {}", lit)),
                            Err(e) => {
                                println!("Error: {}", e);
                                return;
                            }
                        }
                    }
                    if not_nulls.contains(col) {
                        def.push_str(" NOT NULL");
                    }
                    if pk.as_ref() == Some(col) {
                        def.push_str(" PRIMARY KEY");
                    }
                    if uniques.contains(col) {
                        def.push_str(" UNIQUE");
                    }
                    defs.push(def);
                }
                out.push_str(&format!("CREATE TABLE {} ({})\n", name, defs.join(", ")));
                for row in table.select_all() {
                    let mut vals = Vec::new();
                    for col in &columns {
                        match row.get_value(col) {
                            Some(v) if v == "NULL" => vals.push("NULL".to_string()),
                            Some(v) => match dump_literal(&v) {
                                Ok(lit) => vals.push(lit),
                                Err(e) => {
                                    println!("Error: {}", e);
                                    return;
                                }
                            },
                            None => vals.push("NULL".to_string()),
                        }
                    }
                    out.push_str(&format!(
                        "INSERT INTO {} VALUES ({})\n",
                        name,
                        vals.join(", ")
                    ));
                    row_count += 1;
                }
            }
            match std::fs::write(&path, out) {
                Ok(()) => println!(
                    "Exported {} tables, {} rows to '{}'",
                    names.len(),
                    row_count,
                    path
                ),
                Err(e) => println!("Error: could not write '{}': {}", path, e),
            }
        }
        Statement::Import { path } => {
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(e) => {
                    println!("Error: could not read '{}': {}", path, e);
                    return;
                }
            };
            let mut executed = 0usize;
            let mut skipped = 0usize;
            for (idx, line) in content.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with("--") {
                    continue;
                }
                match prepare_statement(line) {
                    PrepareResult::Success(stmt) => {
                        if matches!(
                            stmt,
                            Statement::Export { .. }
                                | Statement::Import { .. }
                                | Statement::Restore { .. }
                        ) {
                            println!(
                                "Error: line {}: EXPORT, IMPORT and RESTORE cannot be nested",
                                idx + 1
                            );
                            return;
                        }
                        if let Statement::CreateTable { table_name, .. } = &stmt {
                            if tables.contains_key(&table_name.to_lowercase()) {
                                skipped += 1;
                                continue;
                            }
                        }
                        execute_statement(stmt, tables, schemas, views, constraints, indexes, tx);
                        executed += 1;
                    }
                    _ => {
                        println!("Error: line {}: could not parse statement", idx + 1);
                        return;
                    }
                }
            }
            println!(
                "Imported {} statements from '{}' ({} existing tables skipped)",
                executed, path, skipped
            );
        }
        Statement::DropView { view_name } => {
            let view_name_lower = view_name.to_lowercase();

            if views.contains_key(&view_name_lower) {
                views.remove(&view_name_lower);
                println!("View '{}' dropped", view_name);
            } else {
                println!("Error: View '{}' does not exist", view_name);
            }
        }
        Statement::ShowTables => {
            let mut table_names: Vec<String> = tables.keys().cloned().collect();
            table_names.sort();

            if table_names.is_empty() {
                println!("No tables found.");
            } else {
                println!("Tables:");
                for name in table_names {
                    println!("  {}", name);
                }
            }
        }
        Statement::ShowUsers => {
            println!("Error: SHOW USERS must be authorized before execution");
        }
        Statement::ShowGrants { .. } => {
            println!("Error: SHOW GRANTS must be authorized before execution");
        }
        Statement::Restore { .. } => {
            println!("Error: RESTORE must be authorized before execution");
        }
        Statement::Backup => {
            println!("Error: BACKUP must be authorized before execution");
        }
        Statement::ShowIndexes => {
            if indexes.is_empty() {
                println!("No indexes defined.");
            } else {
                let mut index_list: Vec<(&String, &(String, Vec<String>))> =
                    indexes.iter().collect();
                index_list.sort_by_key(|(name, _)| name.as_str());
                println!("Indexes:");
                for (idx_name, (tbl, cols)) in index_list {
                    println!("  {} ON {}({})", idx_name, tbl, cols.join(", "));
                }
            }
        }
        Statement::ShowIndexStats => {
            if indexes.is_empty() {
                println!("No indexes defined.");
            } else {
                let mut index_list: Vec<(&String, &(String, Vec<String>))> =
                    indexes.iter().collect();
                index_list.sort_by_key(|(name, _)| name.as_str());
                println!("Index statistics (in-memory, this session):");
                for (idx_name, (tbl, cols)) in index_list {
                    let rows = load_table_by_name(tbl, tables, schemas, indexes)
                        .select_all()
                        .len();
                    println!(
                        "  {} ON {}({}) | uses: {} | rows: {}",
                        idx_name,
                        tbl,
                        cols.join(", "),
                        index_use_count(idx_name),
                        rows
                    );
                }
            }
        }
        Statement::Describe { table_name } => {
            match schemas.get(&table_name).or_else(|| {
                schemas
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&table_name))
                    .map(|(_, columns)| columns)
            }) {
                Some(columns) => {
                    println!("Table: {}", table_name);
                    println!("Columns:");
                    for (position, column) in columns.iter().enumerate() {
                        println!("  {}. {}", position + 1, column);
                    }
                }
                None => println!("Error: Table '{}' does not exist", table_name),
            }
        }
        Statement::CreateIndex {
            index_name,
            table_name,
            column_names,
        } => {
            let index_name_lower = index_name.to_lowercase();
            let table_name_lower = table_name.to_lowercase();
            let column_names_lower: Vec<String> =
                column_names.iter().map(|c| c.to_lowercase()).collect();

            // Check index doesn't already exist
            if indexes.contains_key(&index_name_lower) {
                println!("Error: Index '{}' already exists", index_name);
                return;
            }

            // Check table exists
            if !tables.contains_key(&table_name_lower) && !schemas.contains_key(&table_name_lower) {
                println!("Error: Table '{}' does not exist", table_name);
                return;
            }

            // Check column exists in schema
            let schema = schemas
                .get(&table_name_lower)
                .or_else(|| tables.get(&table_name_lower).map(|t| t.schema()))
                .cloned();

            if let Some(cols) = schema {
                for column_name in &column_names {
                    if !cols.iter().any(|c| c.eq_ignore_ascii_case(column_name)) {
                        println!(
                            "Error: Column '{}' does not exist in table '{}'",
                            column_name, table_name
                        );
                        return;
                    }
                }
            }

            clear_index_use(&index_name_lower);
            indexes.insert(
                index_name_lower.clone(),
                (table_name_lower.clone(), column_names_lower.clone()),
            );
            if let Some(column) = column_names_lower.first().cloned() {
                let table = load_table_by_name(&table_name_lower, tables, schemas, indexes);
                if !table.enable_secondary_index(&column) {
                    indexes.remove(&index_name_lower);
                    println!(
                        "Error: Column '{}' does not exist in table '{}'",
                        column, table_name
                    );
                    return;
                }
            }
            if !tx.active {
                save_indexes(indexes);
            }
            println!(
                "Index '{}' created on {}({})",
                index_name,
                table_name,
                column_names.join(", ")
            );
        }
        Statement::DropIndex { index_name } => {
            let index_name_lower = index_name.to_lowercase();

            if !indexes.contains_key(&index_name_lower) {
                println!("Error: Index '{}' does not exist", index_name);
                return;
            }

            if let Some((table_name, columns)) = indexes.remove(&index_name_lower) {
                if let Some(column) = columns.first() {
                    let still_used = indexes.values().any(|(other_table, other_columns)| {
                        other_table == &table_name && other_columns.first() == Some(column)
                    });
                    if !still_used {
                        if let Some(table) = tables.get_mut(&table_name) {
                            table.disable_secondary_index(column);
                        }
                    }
                }
            }
            if !tx.active {
                save_indexes(indexes);
            }
            println!("Index '{}' dropped", index_name);
        }
        Statement::TruncateTable { table_name } => {
            let table_name_lower = table_name.to_lowercase();

            // Check if table exists
            if !tables.contains_key(&table_name_lower) {
                println!("Error: Table '{}' does not exist", table_name);
                return;
            }

            // Don't allow truncating the default users table
            if table_name_lower == "users" {
                println!("Error: Cannot truncate default table 'users'");
                return;
            }

            let doomed = tables
                .get(&table_name_lower)
                .map(|table| table.select_all().into_iter().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            if let Err(error) =
                delete_violates_foreign_key(&table_name_lower, &doomed, tables, schemas, indexes)
            {
                println!("Error: {}", error);
                return;
            }

            // Clear the table
            let Some(table) = tables.get_mut(&table_name_lower) else {
                println!("Error: Table '{}' does not exist", table_name);
                return;
            };
            let count = table.clear();
            if let Err(e) = table.save() {
                println!("Error saving table: {}", e);
            } else {
                println!("Truncated table '{}' ({} rows deleted)", table_name, count);
            }
        }
        Statement::InsertSelect {
            table_name,
            select_sql,
        } => {
            let (
                distinct,
                cols,
                from_table,
                _join,
                where_clause,
                _group_by,
                _having,
                order_by,
                limit,
                offset,
            ) = match parser::parse_select(&select_sql) {
                Ok(result) => result,
                Err(e) => {
                    println!("Error in SELECT: {}", e);
                    return;
                }
            };
            let src_table_name = from_table.as_deref().unwrap_or("users").to_string();
            let src_schema = get_schema_for(&src_table_name, schemas);
            let resolved_where = if let Some((conditions, operators)) = where_clause {
                match resolve_in_subqueries(&conditions, tables, schemas, indexes) {
                    Ok(resolved) => Some((resolved, operators)),
                    Err(e) => {
                        println!("Error: {}", e);
                        return;
                    }
                }
            } else {
                None
            };
            let owned_rows: Vec<Row> = {
                let tbl = load_table_by_name(&src_table_name, tables, schemas, indexes);
                match resolved_where {
                    None => tbl.select_all().into_iter().cloned().collect(),
                    Some((ref conditions, ref operators)) => {
                        match tbl.select_where_complex(conditions, operators) {
                            Ok(rows) => rows.into_iter().cloned().collect(),
                            Err(e) => {
                                println!("Error: {}", e);
                                return;
                            }
                        }
                    }
                }
            };
            let row_refs: Vec<&Row> = owned_rows.iter().collect();
            let row_refs = apply_sorting(row_refs, order_by);
            let row_refs = apply_distinct(row_refs, distinct);
            let row_refs = apply_offset_limit(row_refs, offset, limit);
            let target_schema = get_schema_for(&table_name, schemas);
            let result_rows: Vec<Vec<String>> = row_refs
                .iter()
                .map(|row| match &cols {
                    None => src_schema
                        .iter()
                        .map(|col| row.get_value(col).unwrap_or_else(|| "NULL".to_string()))
                        .collect(),
                    Some(col_names) if col_names.iter().any(|c| c == "*") => src_schema
                        .iter()
                        .map(|col| row.get_value(col).unwrap_or_else(|| "NULL".to_string()))
                        .collect(),
                    Some(col_names) => col_names
                        .iter()
                        .map(|col| row.eval_col(col).unwrap_or_else(|| "NULL".to_string()))
                        .collect(),
                })
                .collect();
            let mut inserted = 0usize;
            let mut errors = 0usize;
            for values in result_rows {
                match Row::from_values(&target_schema, values) {
                    Ok(row) => {
                        if let Err(error) = foreign_key_violation(
                            &table_name,
                            &row,
                            tables,
                            schemas,
                            indexes,
                        ) {
                            println!("Error inserting row: {}", error);
                            errors += 1;
                            continue;
                        }
                        let tbl = load_table_by_name(&table_name, tables, schemas, indexes);
                        match tbl.insert(row) {
                            Ok(()) => inserted += 1,
                            Err(e) => {
                                println!("Error inserting row: {}", e);
                                errors += 1;
                            }
                        }
                    }
                    Err(e) => {
                        println!("Error building row: {}", e);
                        errors += 1;
                    }
                }
            }
            for tbl in tables.values_mut() {
                let _ = tbl.save();
            }
            if errors == 0 {
                println!("{} row(s) inserted.", inserted);
            } else {
                println!("{} row(s) inserted, {} error(s).", inserted, errors);
            }
        }
        Statement::Union { sql1, sql2, all } => {
            fn collect_rows_for_union(
                sql: &str,
                tables: &mut HashMap<String, Table>,
                schemas: &HashMap<String, Vec<String>>,
                indexes: &HashMap<String, (String, Vec<String>)>,
            ) -> Result<Vec<Vec<String>>, String> {
                let (
                    distinct,
                    cols,
                    from_table,
                    join,
                    where_clause,
                    _group_by,
                    _having,
                    order_by,
                    limit,
                    offset,
                ) = parser::parse_select(sql)?;
                if join.is_some() {
                    return Err("UNION sub-queries do not support JOIN".to_string());
                }
                let table_name = from_table.as_deref().unwrap_or("users").to_string();
                let schema = get_schema_for(&table_name, schemas);
                // Resolve subquery conditions first, while tables is not also borrowed
                let resolved_where = if let Some((conditions, operators)) = where_clause {
                    let resolved = resolve_in_subqueries(&conditions, tables, schemas, indexes)?;
                    Some((resolved, operators))
                } else {
                    None
                };
                // Clone rows immediately so we can release the table borrow
                let owned_rows: Vec<Row> = {
                    let tbl = load_table_by_name(&table_name, tables, schemas, indexes);
                    match resolved_where {
                        None => tbl.select_all().into_iter().cloned().collect(),
                        Some((ref conditions, ref operators)) => tbl
                            .select_where_complex(conditions, operators)?
                            .into_iter()
                            .cloned()
                            .collect(),
                    }
                };
                let row_refs: Vec<&Row> = owned_rows.iter().collect();
                let row_refs = apply_sorting(row_refs, order_by);
                let row_refs = apply_distinct(row_refs, distinct);
                let row_refs = apply_offset_limit(row_refs, offset, limit);
                let result = row_refs
                    .iter()
                    .map(|row| match &cols {
                        None => schema
                            .iter()
                            .map(|col| row.get_value(col).unwrap_or_else(|| "NULL".to_string()))
                            .collect(),
                        Some(col_names) if col_names.iter().any(|c| c == "*") => schema
                            .iter()
                            .map(|col| row.get_value(col).unwrap_or_else(|| "NULL".to_string()))
                            .collect(),
                        Some(col_names) => col_names
                            .iter()
                            .map(|col| row.eval_col(col).unwrap_or_else(|| "NULL".to_string()))
                            .collect(),
                    })
                    .collect();
                Ok(result)
            }

            let rows1 = match collect_rows_for_union(&sql1, tables, schemas, indexes) {
                Ok(r) => r,
                Err(e) => {
                    println!("Error in first query: {}", e);
                    return;
                }
            };
            let rows2 = match collect_rows_for_union(&sql2, tables, schemas, indexes) {
                Ok(r) => r,
                Err(e) => {
                    println!("Error in second query: {}", e);
                    return;
                }
            };
            let mut combined = rows1;
            combined.extend(rows2);
            if !all {
                let mut seen = std::collections::HashSet::new();
                combined = combined
                    .into_iter()
                    .filter(|row| {
                        let key = row.join(", ");
                        if seen.contains(&key) {
                            false
                        } else {
                            seen.insert(key);
                            true
                        }
                    })
                    .collect();
            }
            for row in &combined {
                println!("({})", row.join(", "));
            }
            println!("Executed.");
        }
    }
}

// Helper function to build WHERE clause from conditions and operators
fn build_where_clause(conditions: &[(String, String, String)], operators: &[String]) -> String {
    if conditions.is_empty() {
        return "1=1".to_string();
    }

    let mut clause = String::new();
    for (i, (col, op, val)) in conditions.iter().enumerate() {
        if i > 0 && i - 1 < operators.len() {
            clause.push(' ');
            clause.push_str(&operators[i - 1]);
            clause.push(' ');
        }
        clause.push_str(col);
        clause.push(' ');
        clause.push_str(op);
        clause.push(' ');
        clause.push_str(val);
    }
    clause
}

// Sort rows based on ORDER BY clause
fn apply_sorting(mut rows: Vec<&Row>, order_by: Option<(String, bool)>) -> Vec<&Row> {
    if let Some((column, is_asc)) = order_by {
        let col_name: &str = if let Some(idx) = column.rfind('.') {
            &column[idx + 1..]
        } else {
            &column
        };
        rows.sort_by(|a, b| {
            let cmp = match col_name {
                "id" => a.id.cmp(&b.id),
                "username" => a.username.cmp(&b.username),
                "email" => a.email.cmp(&b.email),
                other => {
                    // Dynamic schema column stored in extras
                    let av = a.extras.get(other).map(|s| s.as_str()).unwrap_or("");
                    let bv = b.extras.get(other).map(|s| s.as_str()).unwrap_or("");
                    // Try numeric comparison first
                    match (av.parse::<f64>(), bv.parse::<f64>()) {
                        (Ok(an), Ok(bn)) => {
                            an.partial_cmp(&bn).unwrap_or(std::cmp::Ordering::Equal)
                        }
                        _ => av.cmp(bv),
                    }
                }
            };
            if is_asc {
                cmp
            } else {
                cmp.reverse()
            }
        });
    }
    rows
}

// Sort joined rows based on ORDER BY clause (supports qualified names)
fn apply_joined_sorting(
    mut jrows: Vec<JoinedRow>,
    order_by: Option<(String, bool)>,
    left_table_name: &str,
    right_table_name: &str,
) -> Vec<JoinedRow> {
    if let Some((column, is_asc)) = order_by {
        let (target_table, col_name): (String, &str) = if let Some(idx) = column.find('.') {
            (column[..idx].to_lowercase(), &column[idx + 1..])
        } else {
            (left_table_name.to_string(), &column)
        };

        fn ord_opt_u32(a: &Option<u32>, b: &Option<u32>) -> std::cmp::Ordering {
            match (a, b) {
                (Some(av), Some(bv)) => av.cmp(bv),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
        }
        fn ord_opt_str(a: &Option<String>, b: &Option<String>) -> std::cmp::Ordering {
            match (a, b) {
                (Some(av), Some(bv)) => av.cmp(bv),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
        }

        jrows.sort_by(|a, b| {
            let cmp = if target_table == left_table_name {
                match col_name {
                    "id" => a.left_id.cmp(&b.left_id),
                    "username" => a.left_username.cmp(&b.left_username),
                    "email" => a.left_email.cmp(&b.left_email),
                    _ => std::cmp::Ordering::Equal,
                }
            } else if target_table == right_table_name {
                match col_name {
                    "id" => ord_opt_u32(&a.right_id, &b.right_id),
                    "username" => ord_opt_str(&a.right_username, &b.right_username),
                    "email" => ord_opt_str(&a.right_email, &b.right_email),
                    _ => std::cmp::Ordering::Equal,
                }
            } else {
                std::cmp::Ordering::Equal
            };
            if is_asc {
                cmp
            } else {
                cmp.reverse()
            }
        });
    }
    jrows
}

// Sort aggregate results by ORDER BY column
// Maps aggregate function names in ORDER BY to their result column indices
fn apply_sorting_to_aggregates(
    mut result_rows: Vec<Vec<String>>,
    order_by: Option<(String, bool)>,
    agg_cols: &[AggregateColumn],
) -> Vec<Vec<String>> {
    if let Some((column, is_asc)) = order_by {
        // Find the index of the column to sort by
        let sort_index = if column.starts_with("count(")
            || column.starts_with("sum(")
            || column.starts_with("avg(")
            || column.starts_with("min(")
            || column.starts_with("max(")
            || column.starts_with("string_agg(")
            || column.starts_with("median(")
            || column.starts_with("mode(")
            || column.starts_with("variance(")
            || column.starts_with("stddev_pop(")
            || column.starts_with("stddev_samp(")
            || column.starts_with("corr(")
        {
            // ORDER BY aggregate function - match by function name
            agg_cols.iter().position(|agg| {
                let agg_str = match agg {
                    AggregateColumn::Count(None) => "count(*)".to_string(),
                    AggregateColumn::Count(Some(col)) => format!("count({})", col),
                    AggregateColumn::CountDistinct(col) => format!("count(distinct {})", col),
                    AggregateColumn::Sum(col) => format!("sum({})", col),
                    AggregateColumn::Avg(col) => format!("avg({})", col),
                    AggregateColumn::Min(col) => format!("min({})", col),
                    AggregateColumn::Max(col) => format!("max({})", col),
                    AggregateColumn::StringAgg(a, b) => format!("string_agg({},{})", a, b),
                    AggregateColumn::Median(col) => format!("median({})", col),
                    AggregateColumn::PercentileCont(col, p) => {
                        format!("percentile_cont({},{})", col, p)
                    }
                    AggregateColumn::PercentileDisc(col, p) => {
                        format!("percentile_disc({},{})", col, p)
                    }
                    AggregateColumn::ApproxPercentile(col, p) => {
                        format!("approx_percentile({},{})", col, p)
                    }
                    AggregateColumn::Mode(col) => format!("mode({})", col),
                    AggregateColumn::Variance(col) => format!("variance({})", col),
                    AggregateColumn::StddevPop(col) => format!("stddev_pop({})", col),
                    AggregateColumn::StddevSamp(col) => format!("stddev_samp({})", col),
                    AggregateColumn::VarSamp(col) => format!("var_samp({})", col),
                    AggregateColumn::Corr(a, b) => format!("corr({},{})", a, b),
                    AggregateColumn::Regular(_) => String::new(),
                };
                agg_str.to_lowercase() == column.to_lowercase()
            })
        } else {
            // ORDER BY regular column - match by column name
            agg_cols.iter().position(|agg| match agg {
                AggregateColumn::Regular(col) => col.to_lowercase() == column.to_lowercase(),
                _ => false,
            })
        };

        if let Some(idx) = sort_index {
            result_rows.sort_by(|a, b| {
                let cmp = if idx < a.len() && idx < b.len() {
                    // Try to parse as numbers first (for aggregates)
                    let a_num = a[idx].parse::<f64>();
                    let b_num = b[idx].parse::<f64>();
                    match (a_num, b_num) {
                        (Ok(an), Ok(bn)) => {
                            // Compare as numbers
                            if an < bn {
                                std::cmp::Ordering::Less
                            } else if an > bn {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Equal
                            }
                        }
                        _ => a[idx].cmp(&b[idx]), // Fall back to string comparison
                    }
                } else {
                    std::cmp::Ordering::Equal
                };
                if is_asc {
                    cmp
                } else {
                    cmp.reverse()
                }
            });
        }
    }
    result_rows
}

// Apply LIMIT and OFFSET to joined results
fn apply_joined_offset_limit(
    jrows: Vec<JoinedRow>,
    offset: Option<u32>,
    limit: Option<u32>,
) -> Vec<JoinedRow> {
    let start = offset.unwrap_or(0) as usize;
    let end = if let Some(lim) = limit {
        start + lim as usize
    } else {
        jrows.len()
    };
    jrows
        .into_iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

// Apply LIMIT and OFFSET to results
fn apply_offset_limit(rows: Vec<&Row>, offset: Option<u32>, limit: Option<u32>) -> Vec<&Row> {
    let start = offset.unwrap_or(0) as usize;
    let end = if let Some(lim) = limit {
        start + lim as usize
    } else {
        rows.len()
    };

    rows.into_iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

// Remove duplicate rows if DISTINCT is enabled
fn apply_distinct(rows: Vec<&Row>, distinct: bool) -> Vec<&Row> {
    if !distinct {
        return rows;
    }

    use std::collections::HashSet;
    let mut seen = HashSet::new();
    let mut unique_rows = Vec::new();

    for row in rows {
        // Include extras in deduplication key so DISTINCT works on dynamic columns
        let mut extras_vec: Vec<(String, String)> = row
            .extras
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        extras_vec.sort_unstable();
        let row_key = (row.id, row.username.clone(), row.email.clone(), extras_vec);
        if seen.insert(row_key) {
            unique_rows.push(row);
        }
    }

    unique_rows
}

const SCHEMA_FILE: &str = "schemas.json";

// Map a logical table name to a backing file path.
fn table_file_for(name: &str) -> String {
    match name.to_lowercase().as_str() {
        // Default primary table
        "users" => "data.json".to_string(),
        // Example secondary tables
        "orders" => "orders.json".to_string(),
        other => format!("{}.json", other),
    }
}

fn restore_file(path: &str, contents: Option<&str>) -> Result<(), String> {
    match contents {
        Some(text) => {
            std::fs::write(path, text).map_err(|e| format!("Failed to restore {}: {}", path, e))
        }
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Failed to remove {}: {}", path, e)),
        },
    }
}

/// Undo the writes of a transaction that has no commit or rollback marker in the WAL.
/// Returns the number of table files restored.
fn recover_unfinished_transactions(
    entries: &[&LogEntry],
    table_path: &dyn Fn(&str) -> String,
    schema_path: &str,
) -> Result<usize, String> {
    // (table images in first-seen order, schema image if logged)
    let mut open: Option<(Vec<(String, Option<String>)>, Option<Option<String>>)> = None;
    for entry in entries {
        match entry {
            LogEntry::TransactionBegin { .. } => open = Some((Vec::new(), None)),
            LogEntry::TableImage {
                table_name, before, ..
            } => {
                if let Some((tables, _)) = open.as_mut() {
                    if !tables.iter().any(|(name, _)| name == table_name) {
                        tables.push((table_name.clone(), before.clone()));
                    }
                }
            }
            LogEntry::SchemaImage { before, .. } => {
                if let Some((_, schema)) = open.as_mut() {
                    *schema = Some(before.clone());
                }
            }
            LogEntry::TransactionCommit { .. } | LogEntry::TransactionRollback { .. } => {
                open = None
            }
            _ => {}
        }
    }

    let Some((tables, schema)) = open else {
        return Ok(0);
    };
    for (name, before) in &tables {
        restore_file(&table_path(name), before.as_deref())?;
    }
    if let Some(before) = schema {
        restore_file(schema_path, before.as_deref())?;
    }
    Ok(tables.len())
}

fn load_schemas() -> HashMap<String, Vec<String>> {
    if Path::new(SCHEMA_FILE).exists() {
        if let Ok(contents) = std::fs::read_to_string(SCHEMA_FILE) {
            if let Ok(schemas) = serde_json::from_str::<HashMap<String, Vec<String>>>(&contents) {
                return schemas;
            }
        }
    }
    HashMap::new()
}

fn save_schemas(schemas: &HashMap<String, Vec<String>>) {
    if let Ok(json) = serde_json::to_string_pretty(schemas) {
        let _ = std::fs::write(SCHEMA_FILE, json);
    }
}

const INDEX_FILE: &str = "indexes.json";

fn load_indexes() -> HashMap<String, (String, Vec<String>)> {
    if Path::new(INDEX_FILE).exists() {
        if let Ok(contents) = std::fs::read_to_string(INDEX_FILE) {
            if let Ok(indexes) =
                serde_json::from_str::<HashMap<String, (String, Vec<String>)>>(&contents)
            {
                return indexes;
            }
        }
    }
    HashMap::new()
}

fn save_indexes(indexes: &HashMap<String, (String, Vec<String>)>) {
    if let Ok(json) = serde_json::to_string_pretty(indexes) {
        let _ = std::fs::write(INDEX_FILE, json);
    }
}

const FOREIGN_KEY_FILE: &str = "foreign_keys.json";

thread_local! {
    static FOREIGN_KEYS: std::cell::RefCell<HashMap<String, Vec<ForeignKey>>> =
        std::cell::RefCell::new(HashMap::new());
}

fn load_foreign_keys() -> HashMap<String, Vec<ForeignKey>> {
    if Path::new(FOREIGN_KEY_FILE).exists() {
        if let Ok(contents) = std::fs::read_to_string(FOREIGN_KEY_FILE) {
            if let Ok(keys) =
                serde_json::from_str::<HashMap<String, Vec<ForeignKey>>>(&contents)
            {
                return keys;
            }
        }
    }
    HashMap::new()
}

fn foreign_keys_snapshot() -> HashMap<String, Vec<ForeignKey>> {
    FOREIGN_KEYS.with(|keys| keys.borrow().clone())
}

fn restore_foreign_keys(keys: HashMap<String, Vec<ForeignKey>>) {
    FOREIGN_KEYS.with(|stored| *stored.borrow_mut() = keys);
}

fn save_foreign_keys() {
    let snapshot = foreign_keys_snapshot();
    if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
        let _ = std::fs::write(FOREIGN_KEY_FILE, json);
    }
}

fn foreign_keys_for(table_name: &str) -> Vec<ForeignKey> {
    FOREIGN_KEYS.with(|keys| {
        keys.borrow()
            .get(&table_name.to_lowercase())
            .cloned()
            .unwrap_or_default()
    })
}

fn is_foreign_key_null(value: &str) -> bool {
    value.is_empty() || value.eq_ignore_ascii_case("NULL")
}

fn foreign_key_values_match(left: &str, right: &str) -> bool {
    if let (Ok(left_number), Ok(right_number)) = (left.parse::<f64>(), right.parse::<f64>()) {
        left_number == right_number
    } else {
        left == right
    }
}

fn referenced_value_exists(
    ref_table: &str,
    ref_column: &str,
    value: &str,
    tables: &mut HashMap<String, Table>,
    schemas: &HashMap<String, Vec<String>>,
    indexes: &HashMap<String, (String, Vec<String>)>,
) -> Result<bool, String> {
    let ref_table = ref_table.to_lowercase();
    if !tables.contains_key(&ref_table) && !schemas.contains_key(&ref_table) {
        return Err(format!("referenced table '{}' does not exist", ref_table));
    }
    let parent = load_table_for_foreign_key(&ref_table, tables, schemas, indexes);
    let ref_column = ref_column.to_lowercase();
    if !parent.schema().iter().any(|column| column == &ref_column) {
        return Err(format!(
            "referenced column '{}' does not exist on '{}'",
            ref_column, ref_table
        ));
    }
    Ok(parent.select_all().iter().any(|row| {
        row.get_value(&ref_column)
            .map(|stored| foreign_key_values_match(&stored, value))
            .unwrap_or(false)
    }))
}

fn load_table_for_foreign_key<'a>(
    name: &str,
    tables: &'a mut HashMap<String, Table>,
    schemas: &HashMap<String, Vec<String>>,
    indexes: &HashMap<String, (String, Vec<String>)>,
) -> &'a mut Table {
    let name_lower = name.to_lowercase();
    let schema = schemas.get(&name_lower).cloned().unwrap_or_else(|| {
        vec![
            "id".to_string(),
            "username".to_string(),
            "email".to_string(),
        ]
    });
    let fresh = !tables.contains_key(&name_lower);
    let table = tables
        .entry(name_lower.clone())
        .or_insert_with(|| Table::new(table_file_for(&name_lower), schema));
    if fresh {
        apply_table_indexes(table, &name_lower, indexes);
    }
    table
}

fn foreign_key_violation(
    table_name: &str,
    row: &Row,
    tables: &mut HashMap<String, Table>,
    schemas: &HashMap<String, Vec<String>>,
    indexes: &HashMap<String, (String, Vec<String>)>,
) -> Result<(), String> {
    for foreign_key in foreign_keys_for(table_name) {
        let Some(value) = row.get_value(&foreign_key.column) else {
            continue;
        };
        if is_foreign_key_null(&value) {
            continue;
        }
        match referenced_value_exists(
            &foreign_key.ref_table,
            &foreign_key.ref_column,
            &value,
            tables,
            schemas,
            indexes,
        ) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "FOREIGN KEY constraint violation on column '{}'",
                    foreign_key.column
                ));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn row_with_column(row: &Row, column: &str, value: &str) -> Row {
    let mut updated = row.clone();
    match column {
        "username" => updated.username = value.to_string(),
        "email" => updated.email = value.to_string(),
        "id" => {
            if let Ok(id) = value.parse() {
                updated.id = id;
            }
        }
        _ => {
            updated.extras.insert(column.to_string(), value.to_string());
        }
    }
    updated
}

fn referenced_value_in_use(
    parent_table: &str,
    ref_column: &str,
    value: &str,
    tables: &mut HashMap<String, Table>,
    schemas: &HashMap<String, Vec<String>>,
    indexes: &HashMap<String, (String, Vec<String>)>,
) -> Result<(), String> {
    if is_foreign_key_null(value) {
        return Ok(());
    }
    let parent_table = parent_table.to_lowercase();
    let ref_column = ref_column.to_lowercase();
    let incoming = FOREIGN_KEYS.with(|keys| {
        keys.borrow()
            .iter()
            .flat_map(|(child, foreign_keys)| {
                foreign_keys.iter().filter_map(|foreign_key| {
                    if foreign_key.ref_table == parent_table && foreign_key.ref_column == ref_column
                    {
                        Some((child.clone(), foreign_key.clone()))
                    } else {
                        None
                    }
                })
            })
            .collect::<Vec<_>>()
    });
    for (child_table, foreign_key) in incoming {
        if !tables.contains_key(&child_table) && !schemas.contains_key(&child_table) {
            continue;
        }
        let child = load_table_for_foreign_key(&child_table, tables, schemas, indexes);
        let referenced = child.select_all().iter().any(|child_row| {
            child_row
                .get_value(&foreign_key.column)
                .map(|stored| foreign_key_values_match(&stored, value))
                .unwrap_or(false)
        });
        if referenced {
            return Err(format!(
                "FOREIGN KEY constraint violation: {}.{} is referenced by {}.{}",
                parent_table, ref_column, child_table, foreign_key.column
            ));
        }
    }
    Ok(())
}

fn delete_violates_foreign_key(
    parent_table: &str,
    rows: &[Row],
    tables: &mut HashMap<String, Table>,
    schemas: &HashMap<String, Vec<String>>,
    indexes: &HashMap<String, (String, Vec<String>)>,
) -> Result<(), String> {
    let parent_table = parent_table.to_lowercase();
    let incoming = FOREIGN_KEYS.with(|keys| {
        keys.borrow()
            .iter()
            .flat_map(|(child, foreign_keys)| {
                foreign_keys.iter().filter_map(|foreign_key| {
                    if foreign_key.ref_table == parent_table {
                        Some((child.clone(), foreign_key.clone()))
                    } else {
                        None
                    }
                })
            })
            .collect::<Vec<_>>()
    });
    for (child_table, foreign_key) in incoming {
        if !tables.contains_key(&child_table) && !schemas.contains_key(&child_table) {
            continue;
        }
        let child = load_table_for_foreign_key(&child_table, tables, schemas, indexes);
        for parent_row in rows {
            let Some(parent_value) = parent_row.get_value(&foreign_key.ref_column) else {
                continue;
            };
            if is_foreign_key_null(&parent_value) {
                continue;
            }
            let referenced = child.select_all().iter().any(|child_row| {
                child_row
                    .get_value(&foreign_key.column)
                    .map(|value| foreign_key_values_match(&value, &parent_value))
                    .unwrap_or(false)
            });
            if referenced {
                return Err(format!(
                    "FOREIGN KEY constraint violation: {}.{} is referenced by {}.{}",
                    parent_table, foreign_key.ref_column, child_table, foreign_key.column
                ));
            }
        }
    }
    Ok(())
}

fn apply_table_indexes(
    table: &mut Table,
    table_name: &str,
    indexes: &HashMap<String, (String, Vec<String>)>,
) {
    for (indexed_table, columns) in indexes.values() {
        if indexed_table == table_name {
            if let Some(column) = columns.first() {
                table.enable_secondary_index(column);
            }
        }
    }
}

const DEFAULTS_FILE: &str = "defaults.json";

// Persisted column DEFAULT values: table name -> column name -> literal value
fn load_defaults() -> HashMap<String, HashMap<String, String>> {
    if Path::new(DEFAULTS_FILE).exists() {
        if let Ok(contents) = std::fs::read_to_string(DEFAULTS_FILE) {
            if let Ok(defaults) =
                serde_json::from_str::<HashMap<String, HashMap<String, String>>>(&contents)
            {
                return defaults;
            }
        }
    }
    HashMap::new()
}

fn save_defaults(
    constraints: &HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    >,
) {
    let defaults: HashMap<String, HashMap<String, String>> = constraints
        .iter()
        .filter(|(_, (_, _, d, _))| !d.is_empty())
        .map(|(table, (_, _, d, _))| (table.clone(), d.clone()))
        .collect();
    if let Ok(json) = serde_json::to_string_pretty(&defaults) {
        let _ = std::fs::write(DEFAULTS_FILE, json);
    }
}

thread_local! {
    // Declared column types per table: table -> (column -> upper-case type). Persisted in types.json.
    static COLUMN_TYPES: std::cell::RefCell<HashMap<String, HashMap<String, String>>> = std::cell::RefCell::new(HashMap::new());
}

const COLUMN_TYPES_FILE: &str = "types.json";

fn load_column_types() -> HashMap<String, HashMap<String, String>> {
    if Path::new(COLUMN_TYPES_FILE).exists() {
        if let Ok(contents) = std::fs::read_to_string(COLUMN_TYPES_FILE) {
            if let Ok(types) =
                serde_json::from_str::<HashMap<String, HashMap<String, String>>>(&contents)
            {
                return types;
            }
        }
    }
    HashMap::new()
}

fn save_column_types() {
    let snapshot: HashMap<String, HashMap<String, String>> =
        COLUMN_TYPES.with(|t| t.borrow().clone());
    if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
        let _ = std::fs::write(COLUMN_TYPES_FILE, json);
    }
}

// Whether a stored value fits a declared data type. TEXT and VARCHAR accept any value.
fn value_matches_type(value: &str, data_type: &str) -> bool {
    match data_type {
        "INT" | "INTEGER" => value.parse::<i32>().is_ok(),
        "SMALLINT" => value.parse::<i16>().is_ok(),
        "BIGINT" => value.parse::<i64>().is_ok(),
        "BOOLEAN" => value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false"),
        "FLOAT" | "DOUBLE" => value.parse::<f64>().map_or(false, |f| f.is_finite()),
        _ => true,
    }
}

// Validates one value against the declared type of table.column.
// The literal NULL is left to the NOT NULL check, since it is not a typed value.
fn check_column_value(table: &str, column: &str, value: &str) -> Result<(), String> {
    if value.eq_ignore_ascii_case("NULL") {
        return Ok(());
    }
    let declared = COLUMN_TYPES.with(|t| {
        t.borrow()
            .get(table)
            .and_then(|cols| cols.get(column).cloned())
    });
    match declared {
        Some(data_type) if !value_matches_type(value, &data_type) => Err(format!(
            "Invalid value '{}' for column '{}' of type {}",
            value, column, data_type
        )),
        _ => Ok(()),
    }
}

const NOT_NULL_FILE: &str = "notnull.json";

// Persisted NOT NULL columns: table name -> list of column names
fn load_not_null() -> HashMap<String, Vec<String>> {
    if Path::new(NOT_NULL_FILE).exists() {
        if let Ok(contents) = std::fs::read_to_string(NOT_NULL_FILE) {
            if let Ok(not_null) = serde_json::from_str::<HashMap<String, Vec<String>>>(&contents) {
                return not_null;
            }
        }
    }
    HashMap::new()
}

fn save_not_null(
    constraints: &HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    >,
) {
    let not_null: HashMap<String, Vec<String>> = constraints
        .iter()
        .filter(|(_, (_, _, _, n))| !n.is_empty())
        .map(|(table, (_, _, _, n))| (table.clone(), n.clone()))
        .collect();
    if let Ok(json) = serde_json::to_string_pretty(&not_null) {
        let _ = std::fs::write(NOT_NULL_FILE, json);
    }
}

const METADATA_FILE: &str = "metadata.json";

// Persisted table catalog entry: PRIMARY KEY and UNIQUE columns for one table
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TableMetadata {
    primary_key: Option<String>,
    unique_columns: Vec<String>,
}

// Build the persisted catalog from the constraint registry, skipping tables with no metadata
fn metadata_snapshot(
    constraints: &HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    >,
) -> HashMap<String, TableMetadata> {
    constraints
        .iter()
        .filter(|(_, (pk, unique, _, _))| pk.is_some() || !unique.is_empty())
        .map(|(table, (pk, unique, _, _))| {
            (
                table.clone(),
                TableMetadata {
                    primary_key: pk.clone(),
                    unique_columns: unique.clone(),
                },
            )
        })
        .collect()
}

fn load_metadata() -> HashMap<String, TableMetadata> {
    if Path::new(METADATA_FILE).exists() {
        if let Ok(contents) = std::fs::read_to_string(METADATA_FILE) {
            if let Ok(metadata) = serde_json::from_str::<HashMap<String, TableMetadata>>(&contents)
            {
                return metadata;
            }
        }
    }
    HashMap::new()
}

fn save_metadata(
    constraints: &HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    >,
) {
    if let Ok(json) = serde_json::to_string_pretty(&metadata_snapshot(constraints)) {
        let _ = std::fs::write(METADATA_FILE, json);
    }
}

fn load_constraints() -> HashMap<
    String,
    (
        Option<String>,
        Vec<String>,
        HashMap<String, String>,
        Vec<String>,
    ),
> {
    let mut constraints: HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    > = HashMap::new();
    // Restore persisted column DEFAULT values
    for (table, defaults) in load_defaults() {
        constraints.insert(table, (None, Vec::new(), defaults, Vec::new()));
    }
    // Restore persisted NOT NULL columns
    for (table, not_null) in load_not_null() {
        constraints
            .entry(table)
            .and_modify(|c| c.3 = not_null.clone())
            .or_insert((None, Vec::new(), HashMap::new(), not_null));
    }
    // Restore persisted PRIMARY KEY and UNIQUE columns
    for (table, meta) in load_metadata() {
        constraints
            .entry(table)
            .and_modify(|c| {
                c.0 = meta.primary_key.clone();
                c.1 = meta.unique_columns.clone();
            })
            .or_insert((
                meta.primary_key,
                meta.unique_columns,
                HashMap::new(),
                Vec::new(),
            ));
    }
    constraints
}

/// Owns all database state. Only one `Engine` should exist per process, and it
/// should be driven from a single thread because some state is thread-local.
struct Engine {
    tables: HashMap<String, Table>,
    views: HashMap<String, String>,
    schemas: HashMap<String, Vec<String>>,
    constraints: HashMap<
        String,
        (
            Option<String>,
            Vec<String>,
            HashMap<String, String>,
            Vec<String>,
        ),
    >,
    indexes: HashMap<String, (String, Vec<String>)>,
    tx_state: TransactionState,
    session: SessionState,
    database_manager: DatabaseManager,
    session_id: String,
}

impl Engine {
    /// Runs WAL recovery, loads persisted state and returns a ready engine.
    fn open() -> Result<Self, String> {
        // Undo any transaction left open by a previous run before tables are loaded
        let recovery = match WriteAheadLog::new("data") {
            Ok(mut wal) => {
                let result = recover_unfinished_transactions(
                    &wal.get_recovery_entries(),
                    &table_file_for,
                    SCHEMA_FILE,
                );
                if result.is_ok() {
                    if let Err(error) = wal.clear_log() {
                        eprintln!("Failed to clear WAL after recovery: {}", error);
                    }
                }
                result
            }
            Err(error) => Err(error),
        };
        match recovery {
            Ok(0) => {}
            Ok(count) => println!(
                "Crash recovery: rolled back {} table file(s) from an unfinished transaction.",
                count
            ),
            Err(error) => return Err(format!("Crash recovery failed: {}", error)),
        }

        let mut database_manager =
            DatabaseManager::new("mash_db", "data", 100, DurabilityConfig::default())
                .map_err(|error| format!("Failed to initialize database persistence: {}", error))?;
        let session_id = database_manager
            .create_connection()
            .map_err(|error| format!("Failed to initialize database session: {}", error))?;

        // Initialize table registry with default "users" table
        let mut tables: HashMap<String, Table> = HashMap::new();
        let default_schema = vec![
            "id".to_string(),
            "username".to_string(),
            "email".to_string(),
        ];
        tables.insert(
            "users".to_string(),
            Table::new("data.json".to_string(), default_schema.clone()),
        );

        // Initialize view registry: store view name -> SELECT query
        let views: HashMap<String, String> = HashMap::new();

        // Restore persisted declared column types
        COLUMN_TYPES.with(|t| *t.borrow_mut() = load_column_types());
        let constraints = load_constraints();

        // Initialize index registry: store index_name -> (table_name, column_names)
        let indexes = load_indexes();
        restore_foreign_keys(load_foreign_keys());

        // Initialize authenticated session state.
        let session = SessionState::new(auth::AuthCatalog::load("auth.json"));

        // Load or initialize schema registry
        let mut schemas = load_schemas();
        if schemas.is_empty() {
            schemas.insert(
                "users".to_string(),
                vec![
                    "id".to_string(),
                    "username".to_string(),
                    "email".to_string(),
                ],
            );
            schemas.insert(
                "orders".to_string(),
                vec![
                    "id".to_string(),
                    "username".to_string(),
                    "email".to_string(),
                ],
            );
            save_schemas(&schemas);
        }

        let tx_state = TransactionState::inactive();

        // Optional: seed a secondary table for JOIN demos if empty
        {
            let mut orders = Table::new("orders.json".to_string(), default_schema.clone());
            if orders.select_all().is_empty() {
                let _ = orders.insert(
                    Row::new(1, "alice".to_string(), "alice@orders.com".to_string()).unwrap(),
                );
                let _ = orders
                    .insert(Row::new(2, "bob".to_string(), "bob@orders.com".to_string()).unwrap());
                let _ = orders.insert(
                    Row::new(3, "charlie".to_string(), "charlie@orders.com".to_string()).unwrap(),
                );
                let _ = orders.save();
            }
            tables.insert("orders".to_string(), orders);
        }

        for (name, table) in tables.iter_mut() {
            apply_table_indexes(table, name, &indexes);
        }

        Ok(Engine {
            tables,
            views,
            schemas,
            constraints,
            indexes,
            tx_state,
            session,
            database_manager,
            session_id,
        })
    }

    /// Executes one line of SQL or a session command and returns everything it printed.
    fn execute_line(&mut self, raw: &str) -> String {
        CAPTURE.with(|capture| *capture.borrow_mut() = Some(String::new()));
        self.run_input(raw);
        CAPTURE.with(|capture| capture.borrow_mut().take().unwrap_or_default())
    }

    fn run_input(&mut self, raw: &str) {
        let input = raw.trim().trim_end_matches(';').trim();

        if input.is_empty() || input.starts_with("--") {
            return;
        }

        if input.starts_with('.') {
            println!("Unrecognized command '{}'", input);
            return;
        }

        match prepare_statement(input) {
            PrepareResult::Success(statement) => {
                if handle_session_statement(&statement, &mut self.session) {
                    if let Some(username) = self.session.current_user.as_deref() {
                        let _ = self
                            .database_manager
                            .login_to_session(&self.session_id, username);
                    }
                    let _ = self
                        .database_manager
                        .update_session_activity(&self.session_id);
                    return;
                }

                execute_authorized_statement(
                    statement,
                    &self.session,
                    &mut self.tables,
                    &mut self.schemas,
                    &mut self.views,
                    &mut self.constraints,
                    &mut self.indexes,
                    &mut self.tx_state,
                    &mut self.database_manager,
                    &self.session_id,
                );
                let _ = self
                    .database_manager
                    .update_session_activity(&self.session_id);
            }
            PrepareResult::UnrecognizedStatement => {
                println!("Unrecognized keyword at start of '{}'", input);
            }
        }
    }

    /// Flushes state to disk and closes the session.
    fn shutdown(mut self) {
        if self.tx_state.active {
            // Keep the WAL images so the next start rolls the open transaction back
            eprintln!(
                "Transaction still open at exit; its changes will be rolled back on next start."
            );
        } else if let Err(error) = self.database_manager.checkpoint() {
            eprintln!("Error completing database checkpoint: {}", error);
        }
        let _ = self.database_manager.close_connection(&self.session_id);
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("serve") {
        server::run();
        return;
    }
    run_repl();
}

fn run_repl() {
    let mut engine = match Engine::open() {
        Ok(engine) => engine,
        Err(error) => {
            eprintln!("{}", error);
            return;
        }
    };

    loop {
        print_prompt();

        let mut input = String::new();
        let bytes_read = match io::stdin().read_line(&mut input) {
            Ok(bytes_read) => bytes_read,
            Err(e) => {
                eprintln!("Error reading input: {}", e);
                break;
            }
        };

        // Exit on EOF (e.g., from piped input or Ctrl+D)
        if bytes_read == 0 {
            break;
        }

        if input.trim() == ".exit" {
            println!("Bye!");
            break;
        }

        let output = engine.execute_line(&input);
        print!("{}", output);
        let _ = io::stdout().flush();
    }

    engine.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfinished_transaction_is_rolled_back_on_recovery() {
        let dir = "test_tx_recovery_unfinished";
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let table_path = |name: &str| format!("{}/{}.json", dir, name);
        let schema_path = format!("{}/schemas.json", dir);
        std::fs::write(table_path("users"), "committed").unwrap();
        std::fs::write(&schema_path, "{\"users\":[]}").unwrap();

        let mut wal = WriteAheadLog::new(dir).unwrap();
        wal.log_transaction_begin("s1").unwrap();
        wal.log_schema_image("s1", Some("{\"users\":[]}".to_string()))
            .unwrap();
        wal.log_table_image("s1", "users", Some("committed".to_string()))
            .unwrap();
        assert!(wal.table_imaged_since_begin("users"));
        assert!(!wal.table_imaged_since_begin("orders"));
        std::fs::write(table_path("users"), "uncommitted").unwrap();
        wal.log_table_image("s1", "orders", None).unwrap();
        std::fs::write(table_path("orders"), "new").unwrap();
        std::fs::write(&schema_path, "{}").unwrap();
        drop(wal);

        let wal = WriteAheadLog::new(dir).unwrap();
        let entries = wal.get_recovery_entries();
        let restored =
            recover_unfinished_transactions(&entries, &table_path, &schema_path).unwrap();
        assert_eq!(restored, 2);
        assert_eq!(
            std::fs::read_to_string(table_path("users")).unwrap(),
            "committed"
        );
        assert!(!Path::new(&table_path("orders")).exists());
        assert_eq!(
            std::fs::read_to_string(&schema_path).unwrap(),
            "{\"users\":[]}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn committed_transaction_is_not_rolled_back_on_recovery() {
        let dir = "test_tx_recovery_committed";
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let table_path = |name: &str| format!("{}/{}.json", dir, name);
        let schema_path = format!("{}/schemas.json", dir);
        std::fs::write(table_path("users"), "after commit").unwrap();

        let mut wal = WriteAheadLog::new(dir).unwrap();
        wal.log_transaction_begin("s1").unwrap();
        wal.log_schema_image("s1", None).unwrap();
        wal.log_table_image("s1", "users", Some("before".to_string()))
            .unwrap();
        wal.log_transaction_commit("s1").unwrap();
        drop(wal);

        let wal = WriteAheadLog::new(dir).unwrap();
        let entries = wal.get_recovery_entries();
        let restored =
            recover_unfinished_transactions(&entries, &table_path, &schema_path).unwrap();
        assert_eq!(restored, 0);
        assert_eq!(
            std::fs::read_to_string(table_path("users")).unwrap(),
            "after commit"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_and_import_statements_are_recognized() {
        assert!(matches!(
            prepare_statement("EXPORT 'backup.sql'"),
            PrepareResult::Success(Statement::Export { path }) if path == "backup.sql"
        ));
        assert!(matches!(
            prepare_statement("IMPORT backup.sql"),
            PrepareResult::Success(Statement::Import { path }) if path == "backup.sql"
        ));
        assert!(matches!(
            prepare_statement("EXPORT"),
            PrepareResult::UnrecognizedStatement
        ));
        assert!(matches!(
            prepare_statement("IMPORT ''"),
            PrepareResult::UnrecognizedStatement
        ));
    }

    #[test]
    fn backup_statement_is_recognized() {
        assert!(matches!(
            prepare_statement("BACKUP"),
            PrepareResult::Success(Statement::Backup)
        ));
        assert!(matches!(
            prepare_statement("backup"),
            PrepareResult::Success(Statement::Backup)
        ));
    }

    #[test]
    fn restore_to_statement_is_recognized() {
        assert!(matches!(
            prepare_statement("RESTORE TO 1700000000"),
            PrepareResult::Success(Statement::Restore {
                timestamp: 1700000000
            })
        ));
        assert!(matches!(
            prepare_statement("restore to 42"),
            PrepareResult::Success(Statement::Restore { timestamp: 42 })
        ));
        assert!(matches!(
            prepare_statement("RESTORE TO"),
            PrepareResult::UnrecognizedStatement
        ));
        assert!(matches!(
            prepare_statement("RESTORE TO yesterday"),
            PrepareResult::UnrecognizedStatement
        ));
        assert!(matches!(
            prepare_statement("RESTORE 42"),
            PrepareResult::UnrecognizedStatement
        ));
    }

    #[test]
    fn export_statement_writes_schema_and_rows() {
        let schema = vec!["id".to_string(), "name".to_string()];
        let mut table = Table::new("export_test_tbl.json".to_string(), schema.clone());
        table
            .insert(Row::from_values(&schema, vec!["1".to_string(), "alice".to_string()]).unwrap())
            .unwrap();
        table
            .insert(
                Row::from_values(&schema, vec!["2".to_string(), "bob smith".to_string()]).unwrap(),
            )
            .unwrap();

        let mut tables: std::collections::HashMap<String, Table> = std::collections::HashMap::new();
        tables.insert("export_test_tbl".to_string(), table);
        let mut schemas: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        schemas.insert("export_test_tbl".to_string(), schema);
        let mut tx_state = TransactionState::inactive();
        let mut views = std::collections::HashMap::new();
        let mut constraints = std::collections::HashMap::new();
        let mut indexes = std::collections::HashMap::new();

        let path = std::env::temp_dir().join("mash_db_export_test.sql");
        let path_str = path.to_string_lossy().to_string();
        let _ = super::execute_statement(
            Statement::Export {
                path: path_str.clone(),
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx_state,
        );

        let contents = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(contents.contains("CREATE TABLE export_test_tbl"));
        assert!(contents.contains("alice"));
        assert!(contents.contains("bob smith"));
    }

    #[test]
    fn show_users_statement_is_recognized() {
        assert!(matches!(
            prepare_statement("SHOW USERS"),
            PrepareResult::Success(Statement::ShowUsers)
        ));
    }

    #[test]
    fn show_index_stats_statement_is_recognized() {
        assert!(matches!(
            prepare_statement("SHOW INDEX STATS"),
            PrepareResult::Success(Statement::ShowIndexStats)
        ));
        assert!(matches!(
            prepare_statement("SHOW INDEXES"),
            PrepareResult::Success(Statement::ShowIndexes)
        ));
    }

    #[test]
    fn index_usage_counter_records_and_clears() {
        let name = "stats_test_idx_usage";
        clear_index_use(name);
        assert_eq!(index_use_count(name), 0);
        record_index_use(name);
        record_index_use(name);
        assert_eq!(index_use_count(name), 2);
        clear_index_use(name);
        assert_eq!(index_use_count(name), 0);
    }

    #[test]
    fn foreign_key_restricts_insert_delete_and_rename() {
        let previous_keys = std::fs::read("foreign_keys.json").ok();
        let previous_catalog = foreign_keys_snapshot();
        let mut tables = HashMap::new();
        let mut schemas = HashMap::new();
        let mut views = HashMap::new();
        let mut constraints = HashMap::new();
        let mut indexes = HashMap::new();
        let mut tx = TransactionState::inactive();
        tx.active = true;

        let run = |sql: &str,
                   tables: &mut HashMap<String, Table>,
                   schemas: &mut HashMap<String, Vec<String>>,
                   views: &mut HashMap<String, String>,
                   constraints: &mut HashMap<
            String,
            (
                Option<String>,
                Vec<String>,
                HashMap<String, String>,
                Vec<String>,
            ),
        >,
                   indexes: &mut HashMap<String, (String, Vec<String>)>,
                   tx: &mut TransactionState| {
            let statement = match prepare_statement(sql) {
                PrepareResult::Success(statement) => statement,
                PrepareResult::UnrecognizedStatement => panic!("should parse: {}", sql),
            };
            execute_statement(
                statement,
                tables,
                schemas,
                views,
                constraints,
                indexes,
                tx,
            );
        };

        run(
            "CREATE TABLE fk_parents (id INTEGER PRIMARY KEY, name TEXT)",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        run(
            "CREATE TABLE fk_children (id INTEGER, parent_id INTEGER REFERENCES fk_parents(id))",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        run(
            "INSERT INTO fk_parents VALUES (1, 'ada')",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        run(
            "INSERT INTO fk_parents VALUES (2, 'bea')",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        run(
            "INSERT INTO fk_children VALUES (1, 1)",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        run(
            "INSERT INTO fk_children VALUES (2, 99)",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        run(
            "INSERT INTO fk_children VALUES (3, NULL)",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );

        let children = tables.get("fk_children").unwrap().select_all();
        assert_eq!(children.len(), 2);
        assert!(children.iter().any(|row| row.id == 1));
        assert!(children.iter().any(|row| row.id == 3));

        run(
            "DELETE FROM fk_parents WHERE id = 1",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        run(
            "DELETE FROM fk_parents WHERE id = 2",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        let parents = tables.get("fk_parents").unwrap().select_all();
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[0].id, 1);

        run(
            "DROP TABLE fk_parents",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        assert!(tables.contains_key("fk_parents"));

        run(
            "ALTER TABLE fk_parents RENAME TO fk_guardians",
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        let renamed = foreign_keys_for("fk_children");
        assert_eq!(renamed.len(), 1);
        assert_eq!(renamed[0].ref_table, "fk_guardians");
        assert!(tables.contains_key("fk_guardians"));
        assert!(!tables.contains_key("fk_parents"));

        restore_foreign_keys(previous_catalog);
        match previous_keys {
            Some(bytes) => std::fs::write("foreign_keys.json", bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file("foreign_keys.json");
            }
        }
        for file in ["fk_parents.json", "fk_children.json", "fk_guardians.json"] {
            let _ = std::fs::remove_file(file);
        }
    }

    #[test]
    fn create_index_on_arbitrary_column_persists_and_filters() {
        let previous_indexes = std::fs::read("indexes.json").ok();
        let schema = vec!["id".to_string(), "sku".to_string(), "name".to_string()];
        let mut table = Table::new("idx_feat_items.json".to_string(), schema.clone());
        table.clear();
        table
            .insert(
                Row::from_values(
                    &schema,
                    vec!["1".to_string(), "SKU-1".to_string(), "Widget".to_string()],
                )
                .unwrap(),
            )
            .unwrap();
        table
            .insert(
                Row::from_values(
                    &schema,
                    vec!["2".to_string(), "SKU-2".to_string(), "Gadget".to_string()],
                )
                .unwrap(),
            )
            .unwrap();

        let mut tables = HashMap::new();
        tables.insert("idx_feat_items".to_string(), table);
        let mut schemas = HashMap::new();
        schemas.insert("idx_feat_items".to_string(), schema);
        let mut views = HashMap::new();
        let mut constraints = HashMap::new();
        let mut indexes = HashMap::new();
        let mut tx = TransactionState::inactive();

        let statement = match prepare_statement("CREATE INDEX idx_sku ON idx_feat_items (sku)") {
            PrepareResult::Success(statement) => statement,
            _ => panic!("CREATE INDEX should parse"),
        };
        execute_statement(
            statement,
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );

        assert!(indexes.contains_key("idx_sku"));
        let saved = std::fs::read_to_string("indexes.json").unwrap();
        assert!(saved.contains("idx_sku"));
        let rows = tables
            .get("idx_feat_items")
            .unwrap()
            .select_where("sku", "=", "SKU-1")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_value("name").as_deref(), Some("Widget"));

        let drop_statement = match prepare_statement("DROP INDEX idx_sku") {
            PrepareResult::Success(statement) => statement,
            _ => panic!("DROP INDEX should parse"),
        };
        execute_statement(
            drop_statement,
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        assert!(!indexes.contains_key("idx_sku"));

        let _ = std::fs::remove_file("idx_feat_items.json");
        match previous_indexes {
            Some(bytes) => std::fs::write("indexes.json", bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file("indexes.json");
            }
        }
    }

    #[test]
    fn show_users_requires_admin_and_returns_sorted_safe_summaries() {
        let mut catalog = auth::AuthCatalog::default();
        catalog.create_account("zoe", "secret", "reader").unwrap();
        catalog.create_account("admin", "secret", "admin").unwrap();
        catalog.create_account("alice", "secret", "writer").unwrap();

        let anonymous = SessionState::new(catalog.clone());
        assert!(list_users_for_admin(&anonymous).is_none());

        let mut regular_user = SessionState::new(catalog.clone());
        regular_user.set_current_user("zoe".to_string());
        assert!(list_users_for_admin(&regular_user).is_none());

        let mut administrator = SessionState::new(catalog);
        administrator.set_current_user("ADMIN".to_string());
        assert_eq!(
            list_users_for_admin(&administrator),
            Some(vec![
                ("admin".to_string(), "admin".to_string()),
                ("alice".to_string(), "writer".to_string()),
                ("zoe".to_string(), "reader".to_string()),
            ])
        );
    }

    #[test]
    fn show_grants_statements_are_recognized() {
        assert!(matches!(
            prepare_statement("SHOW GRANTS"),
            PrepareResult::Success(Statement::ShowGrants { username: None })
        ));
        assert!(matches!(
            prepare_statement("SHOW GRANTS FOR Alice"),
            PrepareResult::Success(Statement::ShowGrants { username: Some(username) })
                if username == "Alice"
        ));
        assert!(matches!(
            prepare_statement("SHOW GRANTS FOR"),
            PrepareResult::UnrecognizedStatement
        ));
    }

    #[test]
    fn show_grants_limits_users_to_own_grants() {
        let mut catalog = auth::AuthCatalog::default();
        catalog.create_account("alice", "secret", "reader").unwrap();
        catalog.create_account("bob", "secret", "writer").unwrap();
        catalog.grant("alice", "select", "users").unwrap();
        catalog.grant("alice", "select", "orders").unwrap();
        catalog.grant("bob", "insert", "orders").unwrap();

        let mut alice = SessionState::new(catalog);
        alice.set_current_user("alice".to_string());
        assert_eq!(
            visible_grants_for_session(&alice, None),
            Ok((
                "alice".to_string(),
                vec![
                    ("select".to_string(), "orders".to_string()),
                    ("select".to_string(), "users".to_string()),
                ]
            ))
        );
        assert!(visible_grants_for_session(&alice, Some("bob")).is_err());
    }

    #[test]
    fn show_grants_allows_admin_to_inspect_other_users() {
        let mut catalog = auth::AuthCatalog::default();
        catalog.create_account("admin", "secret", "admin").unwrap();
        catalog.create_account("alice", "secret", "reader").unwrap();
        catalog.grant("alice", "select", "users").unwrap();

        let mut administrator = SessionState::new(catalog);
        administrator.set_current_user("admin".to_string());
        assert_eq!(
            visible_grants_for_session(&administrator, Some("ALICE")),
            Ok((
                "alice".to_string(),
                vec![("select".to_string(), "users".to_string())]
            ))
        );
        assert!(visible_grants_for_session(&administrator, Some("missing")).is_err());
    }

    fn default_schema() -> Vec<String> {
        vec![
            "id".to_string(),
            "username".to_string(),
            "email".to_string(),
        ]
    }

    #[test]
    fn test_inner_join_basic() {
        // Create and seed two tables: users and orders
        let mut users = Table::new("test_users.json".to_string(), default_schema());
        users.clear();

        // Insert test users
        assert!(users
            .insert(Row::new(1, "alice".to_string(), "alice@example.com".to_string()).unwrap())
            .is_ok());
        assert!(users
            .insert(Row::new(2, "bob".to_string(), "bob@example.com".to_string()).unwrap())
            .is_ok());
        assert!(users
            .insert(Row::new(3, "charlie".to_string(), "charlie@example.com".to_string()).unwrap())
            .is_ok());
        users.save().unwrap();

        let mut orders = Table::new("test_orders.json".to_string(), default_schema());
        orders.clear();

        // Insert test orders with matching IDs
        assert!(orders
            .insert(Row::new(1, "alice".to_string(), "alice@orders.com".to_string()).unwrap())
            .is_ok());
        assert!(orders
            .insert(Row::new(2, "bob".to_string(), "bob@orders.com".to_string()).unwrap())
            .is_ok());
        orders.save().unwrap();

        // Load tables
        let users_loaded = users.select_all();
        let orders_loaded = orders.select_all();

        // Verify both tables have correct rows
        assert_eq!(users_loaded.len(), 3);
        assert_eq!(orders_loaded.len(), 2);
    }

    #[test]
    fn test_join_clause_parsing() {
        let input = "SELECT * FROM users INNER JOIN orders ON id = id";
        let result = parser::parse_select(input);

        assert!(result.is_ok());
        let (_, _, from_table, join, _, _, _, _, _, _) = result.unwrap();

        assert_eq!(from_table, Some("users".to_string()));
        assert!(join.is_some());

        let jc = join.unwrap();
        assert_eq!(jc.table, "orders");
        assert_eq!(jc.on_left, "id");
        assert_eq!(jc.on_right, "id");
        assert_eq!(jc.join_type, parser::JoinType::Inner);
    }

    #[test]
    fn test_left_join_parsing() {
        let input = "SELECT * FROM users LEFT JOIN orders ON username = username";
        let result = parser::parse_select(input);

        assert!(result.is_ok());
        let (_, _, from_table, join, _, _, _, _, _, _) = result.unwrap();

        assert_eq!(from_table, Some("users".to_string()));
        assert!(join.is_some());

        let jc = join.unwrap();
        assert_eq!(jc.table, "orders");
        assert_eq!(jc.join_type, parser::JoinType::Left);
    }

    #[test]
    fn test_select_with_from_clause() {
        let input = "SELECT id, username FROM users";
        let result = parser::parse_select(input);

        assert!(result.is_ok());
        let (_, cols, from_table, join, _, _, _, _, _, _) = result.unwrap();

        assert!(from_table.is_some());
        assert!(join.is_none());
        assert!(cols.is_some());

        let col_list = cols.unwrap();
        assert_eq!(col_list.len(), 2);
        assert_eq!(col_list[0], "id");
        assert_eq!(col_list[1], "username");
    }

    #[test]
    fn test_left_join_execution() {
        // Create test tables
        let mut users = Table::new("test_left_users.json".to_string(), default_schema());
        users.clear();

        // Insert 3 users
        assert!(users
            .insert(Row::new(1, "alice".to_string(), "alice@test.com".to_string()).unwrap())
            .is_ok());
        assert!(users
            .insert(Row::new(2, "bob".to_string(), "bob@test.com".to_string()).unwrap())
            .is_ok());
        assert!(users
            .insert(Row::new(3, "charlie".to_string(), "charlie@test.com".to_string()).unwrap())
            .is_ok());
        users.save().unwrap();

        let mut orders = Table::new("test_left_orders.json".to_string(), default_schema());
        orders.clear();

        // Insert orders for only alice and bob (charlie has no orders)
        assert!(orders
            .insert(Row::new(1, "alice".to_string(), "order1@test.com".to_string()).unwrap())
            .is_ok());
        assert!(orders
            .insert(Row::new(2, "bob".to_string(), "order2@test.com".to_string()).unwrap())
            .is_ok());
        orders.save().unwrap();

        // Simulate LEFT JOIN
        let user_rows = users.select_all();

        // LEFT JOIN should keep all 3 users (even charlie with no orders)
        assert_eq!(user_rows.len(), 3);

        // Apply LEFT JOIN logic manually
        let mut tables: std::collections::HashMap<String, Table> = std::collections::HashMap::new();
        tables.insert("test_left_users".to_string(), users);
        tables.insert("test_left_orders".to_string(), orders);

        let mut schemas: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        schemas.insert(
            "test_left_users".to_string(),
            vec![
                "id".to_string(),
                "username".to_string(),
                "email".to_string(),
            ],
        );
        schemas.insert(
            "test_left_orders".to_string(),
            vec![
                "id".to_string(),
                "username".to_string(),
                "email".to_string(),
            ],
        );

        let mut tx_state = TransactionState::inactive();

        let mut views = std::collections::HashMap::new();
        let mut constraints = std::collections::HashMap::new();
        let mut indexes = std::collections::HashMap::new();
        let _result = super::execute_statement(
            Statement::Select {
                distinct: false,
                columns: None,
                from_table: Some("test_left_users".to_string()),
                join: Some(parser::JoinClause {
                    join_type: parser::JoinType::Left,
                    table: "test_left_orders".to_string(),
                    on_left: "id".to_string(),
                    on_right: "id".to_string(),
                }),
                group_by: None,
                having: None,
                order_by: None,
                limit: None,
                offset: None,
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx_state,
        );
    }

    #[test]
    fn test_right_join_execution() {
        // Create test tables
        let mut users = Table::new("test_right_users.json".to_string(), default_schema());
        users.clear();

        // Insert 2 users
        assert!(users
            .insert(Row::new(1, "alice".to_string(), "alice@test.com".to_string()).unwrap())
            .is_ok());
        assert!(users
            .insert(Row::new(2, "bob".to_string(), "bob@test.com".to_string()).unwrap())
            .is_ok());
        users.save().unwrap();

        let mut orders = Table::new("test_right_orders.json".to_string(), default_schema());
        orders.clear();

        // Insert orders including one without matching user
        assert!(orders
            .insert(Row::new(1, "alice".to_string(), "order1@test.com".to_string()).unwrap())
            .is_ok());
        assert!(orders
            .insert(Row::new(2, "bob".to_string(), "order2@test.com".to_string()).unwrap())
            .is_ok());
        assert!(orders
            .insert(Row::new(3, "david".to_string(), "order3@test.com".to_string()).unwrap())
            .is_ok());
        orders.save().unwrap();

        // RIGHT JOIN should keep only users that have matching orders
        let user_rows = users.select_all();
        assert_eq!(user_rows.len(), 2);
    }

    #[test]
    fn test_right_join_parsing() {
        let input = "SELECT * FROM users RIGHT JOIN orders ON id = id";
        let result = parser::parse_select(input);

        assert!(result.is_ok());
        let (_, _, from_table, join, _, _, _, _, _, _) = result.unwrap();

        assert_eq!(from_table, Some("users".to_string()));
        assert!(join.is_some());

        let jc = join.unwrap();
        assert_eq!(jc.table, "orders");
        assert_eq!(jc.join_type, parser::JoinType::Right);
        assert_eq!(jc.on_left, "id");
        assert_eq!(jc.on_right, "id");
    }

    #[test]
    fn test_analyze_runs() {
        let mut users = Table::new("test_analyze_users.json".to_string(), default_schema());
        users.clear();
        assert!(users
            .insert(Row::new(1, "alice".to_string(), "a@t".to_string()).unwrap())
            .is_ok());
        users.save().unwrap();

        let mut tables: std::collections::HashMap<String, Table> = std::collections::HashMap::new();
        tables.insert("test_analyze_users".to_string(), users);
        let mut schemas: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        schemas.insert(
            "test_analyze_users".to_string(),
            vec![
                "id".to_string(),
                "username".to_string(),
                "email".to_string(),
            ],
        );
        let mut views = std::collections::HashMap::new();
        let mut constraints = std::collections::HashMap::new();
        let mut indexes = std::collections::HashMap::new();
        let mut tx_state = TransactionState::inactive();

        let _ = super::execute_statement(
            Statement::Analyze {
                table_name: "test_analyze_users".to_string(),
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx_state,
        );

        // Stats file should have been created
        assert!(std::path::Path::new("stats_test_analyze_users.json").exists());
        let _ = std::fs::remove_file("stats_test_analyze_users.json");
    }

    #[test]
    fn test_show_stats_specific_table() {
        // First, create and analyze a table
        let mut users = Table::new("test_show_stats.json".to_string(), default_schema());
        users.clear();
        assert!(users
            .insert(Row::new(1, "alice".to_string(), "a@t".to_string()).unwrap())
            .is_ok());
        users.save().unwrap();

        let mut tables: std::collections::HashMap<String, Table> = std::collections::HashMap::new();
        tables.insert("test_show_stats".to_string(), users);
        let mut schemas: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        schemas.insert(
            "test_show_stats".to_string(),
            vec![
                "id".to_string(),
                "username".to_string(),
                "email".to_string(),
            ],
        );
        let mut views = std::collections::HashMap::new();
        let mut constraints = std::collections::HashMap::new();
        let mut indexes = std::collections::HashMap::new();
        let mut tx_state = TransactionState::inactive();

        // Analyze the table first
        let _ = super::execute_statement(
            Statement::Analyze {
                table_name: "test_show_stats".to_string(),
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx_state,
        );

        // Stats file should exist
        assert!(std::path::Path::new("stats_test_show_stats.json").exists());

        // Now show the stats
        let _ = super::execute_statement(
            Statement::ShowStats {
                table_name: Some("test_show_stats".to_string()),
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx_state,
        );

        // Cleanup
        let _ = std::fs::remove_file("stats_test_show_stats.json");
    }

    #[test]
    fn test_describe_table_parsing() {
        match prepare_statement("DESCRIBE users") {
            PrepareResult::Success(Statement::Describe { table_name }) => {
                assert_eq!(table_name, "users");
            }
            _ => panic!("DESCRIBE users should parse as a Describe statement"),
        }

        match prepare_statement("DESC TABLE orders") {
            PrepareResult::Success(Statement::Describe { table_name }) => {
                assert_eq!(table_name, "orders");
            }
            _ => panic!("DESC TABLE orders should parse as a Describe statement"),
        }

        assert!(matches!(
            prepare_statement("DESCRIBE"),
            PrepareResult::UnrecognizedStatement
        ));
    }

    #[test]
    fn test_login_and_logout_session_flow() {
        let catalog = auth::AuthCatalog::default();
        let mut session = SessionState::new(catalog);

        assert!(matches!(
            prepare_statement("LOGIN alice secret"),
            PrepareResult::Success(Statement::Login { .. })
        ));
        assert!(matches!(
            prepare_statement("LOGOUT"),
            PrepareResult::Success(Statement::Logout)
        ));

        session.set_current_user("alice".to_string());
        assert_eq!(session.current_user.as_deref(), Some("alice"));
        session.logout();
        assert_eq!(session.current_user, None);
    }

    #[test]
    fn test_statement_permission_mapping() {
        let insert = match prepare_statement("INSERT INTO products VALUES (1, 'a', 'b')") {
            PrepareResult::Success(statement) => statement,
            PrepareResult::UnrecognizedStatement => panic!("INSERT should parse"),
        };
        assert_eq!(
            statement_permission(&insert),
            Some(("insert", "products".to_string()))
        );

        let describe = match prepare_statement("DESCRIBE TABLE orders") {
            PrepareResult::Success(statement) => statement,
            PrepareResult::UnrecognizedStatement => panic!("DESCRIBE should parse"),
        };
        assert_eq!(
            statement_permission(&describe),
            Some(("select", "orders".to_string()))
        );

        let default_select = match prepare_statement("SELECT *") {
            PrepareResult::Success(statement) => statement,
            PrepareResult::UnrecognizedStatement => panic!("SELECT should parse"),
        };
        assert_eq!(
            statement_permission(&default_select),
            Some(("select", "users".to_string()))
        );
    }

    #[test]
    fn test_user_management_parsing() {
        assert!(matches!(
            prepare_statement("CREATE USER alice PASSWORD secret ROLE reader"),
            PrepareResult::Success(Statement::CreateUser { .. })
        ));
        assert!(matches!(
            prepare_statement("ALTER USER alice PASSWORD newer"),
            PrepareResult::Success(Statement::AlterUser { .. })
        ));
        assert!(matches!(
            prepare_statement("DROP USER alice"),
            PrepareResult::Success(Statement::DropUser { .. })
        ));
        assert!(matches!(
            prepare_statement("RENAME USER alice TO bob"),
            PrepareResult::Success(Statement::RenameUser { .. })
        ));
        assert!(matches!(
            prepare_statement("RENAME USER alice bob"),
            PrepareResult::UnrecognizedStatement
        ));
        assert!(matches!(
            prepare_statement("CREATE USER alice"),
            PrepareResult::UnrecognizedStatement
        ));
    }

    #[test]
    fn test_grant_revoke_parsing() {
        assert!(matches!(
            prepare_statement("GRANT SELECT ON products TO alice"),
            PrepareResult::Success(Statement::Grant { .. })
        ));
        assert!(matches!(
            prepare_statement("REVOKE SELECT ON products FROM alice"),
            PrepareResult::Success(Statement::Revoke { .. })
        ));
    }

    #[test]
    fn test_permission_enforcement_end_to_end() {
        // Comprehensive end-to-end test validating entire auth lifecycle:
        // 1. Create admin account
        // 2. Create regular user account
        // 3. Verify user cannot access tables without grant
        // 4. Admin grants SELECT privilege
        // 5. Verify user can now access
        // 6. Admin revokes privilege
        // 7. Verify user cannot access again

        // Clean up any existing auth.json to start fresh
        let _ = std::fs::remove_file("auth.json");

        let mut state = SessionState::new(auth::AuthCatalog::default());

        // Step 1: Create admin account
        let create_admin = prepare_statement("CREATE USER admin PASSWORD adminpass123 ROLE admin");
        assert!(matches!(
            create_admin,
            PrepareResult::Success(Statement::CreateUser { .. })
        ));
        let stmt = if let PrepareResult::Success(s) = create_admin {
            s
        } else {
            return;
        };
        let result = handle_session_statement(&stmt, &mut state);
        assert!(result, "CREATE USER admin should succeed");
        // Manually login as admin (bypass authentication in test environment)
        state.set_current_user("admin".to_string());

        // Step 2: Create regular user account
        let create_user = prepare_statement("CREATE USER testuser PASSWORD userpass456 ROLE user");
        assert!(matches!(
            create_user,
            PrepareResult::Success(Statement::CreateUser { .. })
        ));
        let stmt2 = if let PrepareResult::Success(s) = create_user {
            s
        } else {
            return;
        };
        let result = handle_session_statement(&stmt2, &mut state);
        assert!(result, "CREATE USER testuser should succeed");
        // Verify both accounts exist in the catalog
        assert!(
            state.catalog.accounts.contains_key("admin"),
            "Admin account should exist"
        );
        assert!(
            state.catalog.accounts.contains_key("testuser"),
            "Test user account should exist"
        );

        // Step 3: Set session to testuser and verify no access
        state.set_current_user("testuser".to_string());

        // Try to select from a table (should fail - no grant)
        let select_stmt = prepare_statement("SELECT * FROM products");
        assert!(matches!(
            select_stmt,
            PrepareResult::Success(Statement::Select { .. })
        ));
        let stmt = if let PrepareResult::Success(s) = select_stmt {
            s
        } else {
            return;
        };
        // For SELECT, we check permissions directly instead of executing via handle_session_statement
        // because handle_session_statement only handles DDL
        let has_access_before_grant = state.catalog.has_grant("testuser", "select", "products")
            || state.catalog.has_grant("testuser", "all", "products");
        assert!(
            !has_access_before_grant,
            "User should not have SELECT access before grant"
        );

        // Step 4: Switch back to admin and grant SELECT privilege
        state.set_current_user("admin".to_string());
        let grant_stmt = prepare_statement("GRANT SELECT ON products TO testuser");
        assert!(matches!(
            grant_stmt,
            PrepareResult::Success(Statement::Grant { .. })
        ));
        let stmt = if let PrepareResult::Success(s) = grant_stmt {
            s
        } else {
            return;
        };
        let result = handle_session_statement(&stmt, &mut state);
        assert!(result, "Admin should be able to grant privileges");

        // Step 5: Verify access now works - check permissions directly
        let has_access_after_grant = state.catalog.has_grant("testuser", "select", "products")
            || state.catalog.has_grant("testuser", "all", "products");
        assert!(
            has_access_after_grant,
            "User should have SELECT access after grant"
        );

        // Step 6: Switch to admin and revoke privilege
        state.set_current_user("admin".to_string());
        let revoke_stmt = prepare_statement("REVOKE SELECT ON products FROM testuser");
        assert!(matches!(
            revoke_stmt,
            PrepareResult::Success(Statement::Revoke { .. })
        ));
        let stmt = if let PrepareResult::Success(s) = revoke_stmt {
            s
        } else {
            return;
        };
        let result = handle_session_statement(&stmt, &mut state);
        assert!(result, "Admin should be able to revoke privileges");

        // Step 7: Verify access is now denied again after revoke
        let has_access_after_revoke = state.catalog.has_grant("testuser", "select", "products")
            || state.catalog.has_grant("testuser", "all", "products");
        assert!(
            !has_access_after_revoke,
            "User should not have SELECT access after revoke"
        );
    }

    #[test]
    fn test_cte_executes_outer_query() {
        let mut users = Table::new("test_cte_users.json".to_string(), default_schema());
        users.clear();
        assert!(users
            .insert(Row::new(1, "alice".to_string(), "a@t".to_string()).unwrap())
            .is_ok());
        users.save().unwrap();

        let mut tables = std::collections::HashMap::new();
        tables.insert("test_cte_users".to_string(), users);
        let mut schemas = std::collections::HashMap::new();
        schemas.insert(
            "test_cte_users".to_string(),
            vec![
                "id".to_string(),
                "username".to_string(),
                "email".to_string(),
            ],
        );
        let mut views = std::collections::HashMap::new();
        let mut constraints = std::collections::HashMap::new();
        let mut indexes = std::collections::HashMap::new();
        let mut tx_state = TransactionState::inactive();

        let statement = match prepare_statement(
            "WITH recent_users AS (SELECT * FROM test_cte_users) SELECT * FROM recent_users",
        ) {
            PrepareResult::Success(statement) => statement,
            PrepareResult::UnrecognizedStatement => panic!("CTE should parse"),
        };
        execute_statement(
            statement,
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx_state,
        );

        assert!(!views.contains_key("recent_users"));
        let _ = std::fs::remove_file("test_cte_users.json");
    }

    #[test]
    fn test_show_stats_all_tables() {
        // First, create and analyze a table
        let mut users = Table::new("test_show_all_stats.json".to_string(), default_schema());
        users.clear();
        assert!(users
            .insert(Row::new(1, "alice".to_string(), "a@t".to_string()).unwrap())
            .is_ok());
        users.save().unwrap();

        let mut tables: std::collections::HashMap<String, Table> = std::collections::HashMap::new();
        tables.insert("test_show_all_stats".to_string(), users);
        let mut schemas: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        schemas.insert(
            "test_show_all_stats".to_string(),
            vec![
                "id".to_string(),
                "username".to_string(),
                "email".to_string(),
            ],
        );
        let mut views = std::collections::HashMap::new();
        let mut constraints = std::collections::HashMap::new();
        let mut indexes = std::collections::HashMap::new();
        let mut tx_state = TransactionState::inactive();

        // Analyze the table
        let _ = super::execute_statement(
            Statement::Analyze {
                table_name: "test_show_all_stats".to_string(),
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx_state,
        );

        // Stats file should exist
        assert!(std::path::Path::new("stats_test_show_all_stats.json").exists());

        // Now show all stats (no table specified)
        let _ = super::execute_statement(
            Statement::ShowStats { table_name: None },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx_state,
        );

        // Cleanup
        let _ = std::fs::remove_file("stats_test_show_all_stats.json");
    }

    #[test]
    fn test_inner_join_filters_correctly() {
        // Create test tables
        let mut users = Table::new("test_inner_users.json".to_string(), default_schema());
        users.clear();

        // Insert 3 users
        assert!(users
            .insert(Row::new(1, "alice".to_string(), "alice@test.com".to_string()).unwrap())
            .is_ok());
        assert!(users
            .insert(Row::new(2, "bob".to_string(), "bob@test.com".to_string()).unwrap())
            .is_ok());
        assert!(users
            .insert(Row::new(3, "charlie".to_string(), "charlie@test.com".to_string()).unwrap())
            .is_ok());
        users.save().unwrap();

        let mut orders = Table::new("test_inner_orders.json".to_string(), default_schema());
        orders.clear();

        // Insert orders for only alice (id=1)
        assert!(orders
            .insert(Row::new(1, "alice".to_string(), "order1@test.com".to_string()).unwrap())
            .is_ok());
        orders.save().unwrap();

        // INNER JOIN should return only 1 user (alice)
        let user_rows = users.select_all();
        let orders_table = orders;

        // Apply INNER JOIN manually
        let mut matched_count = 0;
        for row in &user_rows {
            if let Ok(matches) = orders_table.select_where("id", "=", &row.id.to_string()) {
                if !matches.is_empty() {
                    matched_count += 1;
                }
            }
        }

        assert_eq!(matched_count, 1, "INNER JOIN should match only 1 user");
    }

    #[test]
    fn test_count_column_includes_id_values() {
        let schema = vec!["id".to_string(), "grp".to_string(), "val".to_string()];
        let rows = vec![
            Row::from_values(
                &schema,
                vec!["1".to_string(), "a".to_string(), "10".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["2".to_string(), "a".to_string(), "20".to_string()],
            )
            .unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let count_id = super::compute_aggregate(
            &AggregateColumn::Count(Some("id".to_string())),
            &row_refs,
            &schema,
        );
        let count_star =
            super::compute_aggregate(&AggregateColumn::Count(None), &row_refs, &schema);

        assert_eq!(count_id, "2");
        assert_eq!(count_star, "2");
    }

    #[test]
    fn test_string_agg_concatenates_values() {
        let schema = vec!["id".to_string(), "grp".to_string(), "name".to_string()];
        let rows = vec![
            Row::from_values(
                &schema,
                vec!["1".to_string(), "a".to_string(), "alice".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["2".to_string(), "a".to_string(), "bob".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["3".to_string(), "b".to_string(), "charlie".to_string()],
            )
            .unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StringAgg("name".to_string(), ",".to_string());
        // apply to first two rows (group 'a')
        let group_rows = vec![row_refs[0], row_refs[1]];
        let res = super::compute_aggregate(&agg, &group_rows, &schema);
        assert_eq!(res, "alice,bob");
    }

    #[test]
    fn test_string_agg_skips_null_values() {
        let schema = vec!["id".to_string(), "grp".to_string(), "name".to_string()];
        let rows = vec![
            Row::from_values(
                &schema,
                vec!["1".to_string(), "a".to_string(), "alice".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["2".to_string(), "a".to_string(), "NULL".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["3".to_string(), "a".to_string(), "bob".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["4".to_string(), "a".to_string(), "".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["5".to_string(), "a".to_string(), "charlie".to_string()],
            )
            .unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StringAgg("name".to_string(), "|".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Should skip NULL and empty string values
        assert_eq!(res, "alice|bob|charlie");
    }

    #[test]
    fn test_string_agg_all_nulls_returns_null() {
        let schema = vec!["id".to_string(), "name".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StringAgg("name".to_string(), ",".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // When all values are NULL/empty, should return NULL
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_median_odd_count() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "10".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "30".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "20".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "50".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "40".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Median("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Sorted: [10, 20, 30, 40, 50], median is 30
        assert_eq!(res, "30");
    }

    #[test]
    fn test_median_even_count() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "10".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "40".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "20".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "30".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Median("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Sorted: [10, 20, 30, 40], median is (20+30)/2 = 25
        assert_eq!(res, "25");
    }

    #[test]
    fn test_median_skips_null_values() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "10".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "30".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "20".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Median("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Should skip NULL and empty, sorted: [10, 20, 30], median is 20
        assert_eq!(res, "20");
    }

    #[test]
    fn test_median_all_nulls_returns_null() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Median("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // When all values are NULL/empty, should return NULL
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_mode_basic() {
        let schema = vec!["id".to_string(), "category".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "A".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "B".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "A".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "C".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "A".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Mode("category".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // A appears 3 times, B once, C once - mode is A
        assert_eq!(res, "A");
    }

    #[test]
    fn test_mode_with_tie() {
        let schema = vec!["id".to_string(), "category".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "A".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "B".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "A".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "B".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Mode("category".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Both A and B appear 2 times - should return one of them
        assert!(res == "A" || res == "B");
    }

    #[test]
    fn test_mode_skips_null_values() {
        let schema = vec!["id".to_string(), "category".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "A".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "B".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "A".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Mode("category".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Should skip NULL and empty, A appears 2 times, B once - mode is A
        assert_eq!(res, "A");
    }

    #[test]
    fn test_mode_all_nulls_returns_null() {
        let schema = vec!["id".to_string(), "category".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Mode("category".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // When all values are NULL/empty, should return NULL
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_variance_basic() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "1".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "2".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "3".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "4".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "5".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Variance("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Mean = 3, variance = ((1-3)^2 + (2-3)^2 + (3-3)^2 + (4-3)^2 + (5-3)^2) / 5 = (4+1+0+1+4)/5 = 2
        assert_eq!(res, "2");
    }

    #[test]
    fn test_variance_single_value() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows =
            vec![Row::from_values(&schema, vec!["1".to_string(), "42".to_string()]).unwrap()];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Variance("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Single value, variance = 0
        assert_eq!(res, "0");
    }

    #[test]
    fn test_variance_skips_null_values() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "2".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "4".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "6".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Variance("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Values: 2, 4, 6; mean = 4; variance = ((2-4)^2 + (4-4)^2 + (6-4)^2) / 3 = (4+0+4)/3 = 2.666...
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 2.666666).abs() < 0.001);
    }

    #[test]
    fn test_variance_all_nulls_returns_null() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Variance("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_approx_percentile_small_exact() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "10".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "20".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "30".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "40".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "50".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::ApproxPercentile("value".to_string(), "0.5".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Median of [10,20,30,40,50] is 30
        assert_eq!(res, "30");
    }

    #[test]
    fn test_approx_percentile_large_sampled() {
        // Generate a large dataset; values increasing from 1..=5000
        let schema = vec!["id".to_string(), "value".to_string()];
        let mut rows: Vec<Row> = Vec::new();
        for i in 1..=5000 {
            rows.push(Row::from_values(&schema, vec![i.to_string(), i.to_string()]).unwrap());
        }
        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::ApproxPercentile("value".to_string(), "0.5".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // For 1..=5000 median is ~2500.5; allow a generous tolerance due to sampling
        let val: f64 = res.parse().unwrap();
        assert!((val - 2500.5).abs() < 150.0);
    }

    #[test]
    fn test_var_samp_basic() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "1".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "2".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "3".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "4".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "5".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::VarSamp("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Sample variance = 2.5
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 2.5).abs() < 0.0001);
    }

    #[test]
    fn test_var_samp_single_value_returns_null() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows =
            vec![Row::from_values(&schema, vec!["1".to_string(), "42".to_string()]).unwrap()];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::VarSamp("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_var_samp_skips_null_values() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "2".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "4".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "6".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::VarSamp("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Values: 2,4,6 => sample variance = 4
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 4.0).abs() < 0.0001);
    }

    #[test]
    fn test_var_samp_all_nulls_returns_null() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::VarSamp("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_corr_basic() {
        let schema = vec!["id".to_string(), "x".to_string(), "y".to_string()];
        let rows = vec![
            Row::from_values(
                &schema,
                vec!["1".to_string(), "1".to_string(), "1".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["2".to_string(), "2".to_string(), "2".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["3".to_string(), "3".to_string(), "3".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["4".to_string(), "4".to_string(), "4".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["5".to_string(), "5".to_string(), "5".to_string()],
            )
            .unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Corr("x".to_string(), "y".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 1.0).abs() < 0.0001);
    }

    #[test]
    fn test_corr_single_value_returns_null() {
        let schema = vec!["id".to_string(), "x".to_string(), "y".to_string()];
        let rows = vec![Row::from_values(
            &schema,
            vec!["1".to_string(), "42".to_string(), "43".to_string()],
        )
        .unwrap()];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Corr("x".to_string(), "y".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_corr_skips_null_values() {
        let schema = vec!["id".to_string(), "x".to_string(), "y".to_string()];
        let rows = vec![
            Row::from_values(
                &schema,
                vec!["1".to_string(), "1".to_string(), "1".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["2".to_string(), "2".to_string(), "NULL".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["3".to_string(), "3".to_string(), "3".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["4".to_string(), "".to_string(), "4".to_string()],
            )
            .unwrap(),
            Row::from_values(
                &schema,
                vec!["5".to_string(), "5".to_string(), "5".to_string()],
            )
            .unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::Corr("x".to_string(), "y".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Remaining pairs: (1,1), (3,3), (5,5) -> correlation 1.0
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 1.0).abs() < 0.0001);
    }

    #[test]
    fn test_stddev_pop_basic() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "1".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "2".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "3".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "4".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "5".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StddevPop("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Population variance = 2, stddev = sqrt(2)
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 2f64.sqrt()).abs() < 0.0001);
    }

    #[test]
    fn test_stddev_pop_single_value() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows =
            vec![Row::from_values(&schema, vec!["1".to_string(), "42".to_string()]).unwrap()];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StddevPop("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        assert_eq!(res, "0");
    }

    #[test]
    fn test_stddev_pop_skips_null_values() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "2".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "4".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "6".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StddevPop("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Values: 2,4,6; mean = 4; variance = ((2-4)^2 + (4-4)^2 + (6-4)^2) / 3 = (4+0+4)/3 = 2.666...
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 2.666666_f64.sqrt()).abs() < 0.001);
    }

    #[test]
    fn test_stddev_pop_all_nulls_returns_null() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StddevPop("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_stddev_samp_basic() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "1".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "2".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "3".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "4".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "5".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StddevSamp("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Sample variance = 2.5, stddev = sqrt(2.5)
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 2.5f64.sqrt()).abs() < 0.0001);
    }

    #[test]
    fn test_stddev_samp_single_value() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows =
            vec![Row::from_values(&schema, vec!["1".to_string(), "42".to_string()]).unwrap()];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StddevSamp("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        assert_eq!(res, "NULL");
    }

    #[test]
    fn test_stddev_samp_skips_null_values() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "2".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["3".to_string(), "4".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["4".to_string(), "".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["5".to_string(), "6".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StddevSamp("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        // Values: 2,4,6 => sample variance = ( (2-4)^2 + (4-4)^2 + (6-4)^2 ) / (3-1) = 8/2 = 4, stddev = 2
        let result_f64: f64 = res.parse().unwrap();
        assert!((result_f64 - 2.0).abs() < 0.0001);
    }

    #[test]
    fn test_stddev_samp_all_nulls_returns_null() {
        let schema = vec!["id".to_string(), "value".to_string()];
        let rows = vec![
            Row::from_values(&schema, vec!["1".to_string(), "NULL".to_string()]).unwrap(),
            Row::from_values(&schema, vec!["2".to_string(), "".to_string()]).unwrap(),
        ];

        let row_refs: Vec<&Row> = rows.iter().collect();
        let agg = super::AggregateColumn::StddevSamp("value".to_string());
        let res = super::compute_aggregate(&agg, &row_refs, &schema);
        assert_eq!(res, "NULL");
    }

    #[test]
    fn durable_insert_updates_wal_and_metadata() {
        let persistence_path = "test_dispatch_persistence";
        let table_path = "test_dispatch_users.json";
        let _ = std::fs::remove_dir_all(persistence_path);
        let _ = std::fs::remove_file(table_path);

        let schema = default_schema();
        let mut tables = HashMap::new();
        tables.insert(
            "users".to_string(),
            Table::new(table_path.to_string(), schema.clone()),
        );
        let mut schemas = HashMap::new();
        schemas.insert("users".to_string(), schema);
        let mut views = HashMap::new();
        let mut constraints = HashMap::new();
        let mut indexes = HashMap::new();
        let mut transaction = TransactionState::inactive();
        let session = SessionState::new(auth::AuthCatalog::default());
        let mut manager = DatabaseManager::new(
            "test_dispatch",
            persistence_path,
            1,
            DurabilityConfig::default(),
        )
        .unwrap();

        execute_authorized_statement(
            Statement::Insert {
                table_name: Some("users".to_string()),
                values: vec![
                    "1".to_string(),
                    "alice".to_string(),
                    "alice@example.com".to_string(),
                ],
            },
            &session,
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut transaction,
            &mut manager,
            "test-session",
        );

        assert_eq!(tables["users"].select_all().len(), 1);
        let metadata: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{}/metadata.json", persistence_path)).unwrap(),
        )
        .unwrap();
        assert_eq!(metadata["tables"]["users"]["row_count"], 1);
        let wal = std::fs::read_to_string(format!("{}/wal.log", persistence_path)).unwrap();
        assert_eq!(wal.lines().count(), 2);
        let audit = std::fs::read_to_string(format!("{}/audit.log", persistence_path)).unwrap();
        let audit_entry: serde_json::Value =
            serde_json::from_str(audit.lines().next().unwrap()).unwrap();
        assert_eq!(audit_entry["operation"], "INSERT");
        assert_eq!(audit_entry["table_name"], "users");
        assert_eq!(audit_entry["session_id"], "test-session");
        assert_eq!(audit_entry["success"], true);

        let _ = std::fs::remove_dir_all(persistence_path);
        let _ = std::fs::remove_file(table_path);
    }

    fn not_null_test_state(
        table: &str,
        defaults: HashMap<String, String>,
        not_null: Vec<String>,
    ) -> (
        HashMap<String, Table>,
        HashMap<String, Vec<String>>,
        HashMap<
            String,
            (
                Option<String>,
                Vec<String>,
                HashMap<String, String>,
                Vec<String>,
            ),
        >,
        TransactionState,
    ) {
        let schema = default_schema();
        let mut tables = HashMap::new();
        let mut table_obj = Table::new(format!("{}.json", table), schema.clone());
        table_obj.clear();
        tables.insert(table.to_string(), table_obj);
        let mut schemas = HashMap::new();
        schemas.insert(table.to_string(), schema);
        let mut constraints = HashMap::new();
        constraints.insert(table.to_string(), (None, Vec::new(), defaults, not_null));
        let tx = TransactionState::inactive();
        (tables, schemas, constraints, tx)
    }

    #[test]
    fn table_metadata_snapshot_keeps_primary_key_and_unique() {
        let mut constraints = HashMap::new();
        constraints.insert(
            "people".to_string(),
            (
                Some("id".to_string()),
                vec!["email".to_string()],
                HashMap::new(),
                Vec::new(),
            ),
        );
        constraints.insert(
            "plain".to_string(),
            (None, Vec::new(), HashMap::new(), Vec::new()),
        );

        let snapshot = metadata_snapshot(&constraints);
        assert_eq!(snapshot.len(), 1);
        let json = serde_json::to_string(&snapshot).unwrap();
        let restored: HashMap<String, TableMetadata> = serde_json::from_str(&json).unwrap();
        assert_eq!(restored["people"].primary_key.as_deref(), Some("id"));
        assert_eq!(restored["people"].unique_columns, vec!["email".to_string()]);
    }

    #[test]
    fn not_null_insert_rejects_empty_and_null_values() {
        let table = "nn_insert_test";
        let _ = std::fs::remove_file(format!("{}.json", table));
        let (mut tables, mut schemas, mut constraints, mut tx) =
            not_null_test_state(table, HashMap::new(), vec!["username".to_string()]);
        let mut views = HashMap::new();
        let mut indexes = HashMap::new();

        let insert = |vals: Vec<&str>| Statement::Insert {
            table_name: Some(table.to_string()),
            values: vals.into_iter().map(|s| s.to_string()).collect(),
        };

        execute_statement(
            insert(vec!["1", "", "a@x.com"]),
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        execute_statement(
            insert(vec!["2", "NULL", "b@x.com"]),
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        assert_eq!(tables[table].select_all().len(), 0);

        execute_statement(
            insert(vec!["3", "carol", "c@x.com"]),
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        assert_eq!(tables[table].select_all().len(), 1);

        let _ = std::fs::remove_file(format!("{}.json", table));
    }

    #[test]
    fn not_null_update_rejects_empty_value() {
        let table = "nn_update_test";
        let _ = std::fs::remove_file(format!("{}.json", table));
        let (mut tables, mut schemas, mut constraints, mut tx) =
            not_null_test_state(table, HashMap::new(), vec!["username".to_string()]);
        let mut views = HashMap::new();
        let mut indexes = HashMap::new();

        execute_statement(
            Statement::Insert {
                table_name: Some(table.to_string()),
                values: vec!["1".to_string(), "alice".to_string(), "a@x.com".to_string()],
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        execute_statement(
            Statement::Update {
                table_name: Some(table.to_string()),
                id: 1,
                assignments: vec![("username".to_string(), "".to_string())],
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        let rows = tables[table].select_all();
        assert_eq!(rows.len(), 1);
        assert!(rows[0]
            .get_value("username")
            .map_or(false, |v| v == "alice"));

        let _ = std::fs::remove_file(format!("{}.json", table));
    }

    #[test]
    fn value_matches_type_checks_each_supported_type() {
        assert!(value_matches_type("-5", "INT"));
        assert!(!value_matches_type("3.5", "INTEGER"));
        assert!(value_matches_type("32767", "SMALLINT"));
        assert!(!value_matches_type("40000", "SMALLINT"));
        assert!(value_matches_type("9999999999", "BIGINT"));
        assert!(value_matches_type("TRUE", "BOOLEAN"));
        assert!(!value_matches_type("yes", "BOOLEAN"));
        assert!(value_matches_type("3.14", "FLOAT"));
        assert!(!value_matches_type("abc", "DOUBLE"));
        assert!(value_matches_type("anything at all", "TEXT"));
        assert!(value_matches_type("", "VARCHAR"));
    }

    #[test]
    fn data_types_enforced_on_insert_and_update() {
        let table = "dt_enforce_test";
        let _ = std::fs::remove_file(format!("{}.json", table));
        let (mut tables, mut schemas, mut constraints, mut tx) =
            not_null_test_state(table, HashMap::new(), Vec::new());
        let mut views = HashMap::new();
        let mut indexes = HashMap::new();
        let mut types = HashMap::new();
        types.insert("id".to_string(), "INT".to_string());
        COLUMN_TYPES.with(|t| t.borrow_mut().insert(table.to_string(), types));

        let insert = |id: &str| Statement::Insert {
            table_name: Some(table.to_string()),
            values: vec![id.to_string(), "bob".to_string(), "b@x.com".to_string()],
        };

        execute_statement(
            insert("abc"),
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        assert_eq!(tables[table].select_all().len(), 0);

        execute_statement(
            insert("1"),
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        assert_eq!(tables[table].select_all().len(), 1);

        execute_statement(
            Statement::Update {
                table_name: Some(table.to_string()),
                id: 1,
                assignments: vec![("id".to_string(), "xyz".to_string())],
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        let rows = tables[table].select_all();
        assert!(rows[0].get_value("id").map_or(false, |v| v == "1"));

        let _ = std::fs::remove_file(format!("{}.json", table));
        COLUMN_TYPES.with(|t| t.borrow_mut().remove(table));
    }

    #[test]
    fn default_padding_still_applies_with_not_null() {
        let table = "nn_default_test";
        let _ = std::fs::remove_file(format!("{}.json", table));
        let mut defaults = HashMap::new();
        defaults.insert("email".to_string(), "none".to_string());
        let (mut tables, mut schemas, mut constraints, mut tx) =
            not_null_test_state(table, defaults, vec!["username".to_string()]);
        let mut views = HashMap::new();
        let mut indexes = HashMap::new();

        execute_statement(
            Statement::Insert {
                table_name: Some(table.to_string()),
                values: vec!["1".to_string(), "dave".to_string()],
            },
            &mut tables,
            &mut schemas,
            &mut views,
            &mut constraints,
            &mut indexes,
            &mut tx,
        );
        let rows = tables[table].select_all();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].get_value("email").map_or(false, |v| v == "none"));

        let _ = std::fs::remove_file(format!("{}.json", table));
    }
}
