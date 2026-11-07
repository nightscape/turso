use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use turso_core::mvcc::yield_hooks::YieldPointMarker;
use turso_core::mvcc::yield_points::{YieldInjector, YieldPoint};
use turso_core::storage::{BTreeWriteYieldPoint, BTREE_WRITE_YIELD_FAMILY};
use turso_core::{
    ConnectOpts, Connection, Database, DatabaseOpts, OpenFlags, SessionRole, StepResult,
};
use turso_sqlite::SqliteDialect;

/// Yields at the `fire_at`-th balance of the btree `selection_key` names,
/// and counts every balance.
#[derive(Debug)]
struct NthBalanceYield {
    selection_key: u64,
    fire_at: u64,
    hits: AtomicU64,
}

impl YieldInjector for NthBalanceYield {
    fn should_yield(&self, _instance_id: u64, selection_key: u64, point: YieldPoint) -> bool {
        if point != BTreeWriteYieldPoint::AfterInsertOverflowCellBeforeBalance.point()
            || selection_key != self.selection_key
        {
            return false;
        }
        self.hits.fetch_add(1, Ordering::AcqRel) + 1 == self.fire_at
    }
}

const VIEW: &str = "CREATE MATERIALIZED VIEW tree AS \
     WITH RECURSIVE t(id, payload, depth) AS ( \
       SELECT id, payload, 0 FROM node WHERE parent IS NULL \
       UNION ALL \
       SELECT n.id, n.payload, t.depth + 1 FROM node n JOIN t ON n.parent = t.id) \
     SELECT id, depth, length(payload) FROM t";

const FRESH: &str = "WITH RECURSIVE t(id, payload, depth) AS ( \
       SELECT id, payload, 0 FROM node WHERE parent IS NULL \
       UNION ALL \
       SELECT n.id, n.payload, t.depth + 1 FROM node n JOIN t ON n.parent = t.id) \
     SELECT id, depth, length(payload) FROM t ORDER BY id";

/// Four levels of 12 rows below root 1; every row carries a 3000-byte
/// payload, so each round's writes to the CTE table balance its btree.
const BULK_INSERT: &str =
    "WITH RECURSIVE c(x) AS (SELECT 2 UNION ALL SELECT x + 1 FROM c WHERE x < 49) \
     INSERT INTO node SELECT x, CASE WHEN x < 14 THEN 1 ELSE x - 12 END, zeroblob(3000) FROM c";

fn open(name: &str) -> Arc<Connection> {
    #[allow(clippy::arc_with_non_send_sync)]
    let io: Arc<dyn turso_core::IO> = Arc::new(turso_core::MemoryIO::new());
    let db = Database::open_file_with_flags(
        io,
        name,
        OpenFlags::default(),
        DatabaseOpts::new().with_views(true),
        None,
        Arc::new(SqliteDialect),
    )
    .unwrap();
    db.connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap()
}

fn rows(conn: &Arc<Connection>, sql: &str) -> Vec<Vec<String>> {
    conn.query(sql)
        .unwrap()
        .unwrap()
        .run_collect_rows()
        .unwrap()
        .into_iter()
        .map(|row| row.iter().map(|value| value.to_string()).collect())
        .collect()
}

#[test]
fn a_yield_while_writing_the_cte_table_resumes_in_the_same_round() {
    let conn = open("fixpoint-yield.db");
    conn.execute("CREATE TABLE node(id INTEGER PRIMARY KEY, parent INTEGER, payload BLOB)")
        .unwrap();
    conn.execute("INSERT INTO node VALUES (1, NULL, zeroblob(3000))")
        .unwrap();
    conn.execute(VIEW).unwrap();
    let cte_table_root: i64 = rows(
        &conn,
        "SELECT rootpage FROM sqlite_schema WHERE type = 'table' \
         AND name LIKE '__turso_internal_dbsp_state_v%_tree__n%'",
    )[0][0]
        .parse()
        .unwrap();
    let selection_key = BTREE_WRITE_YIELD_FAMILY ^ cte_table_root as u64;

    let counter = Arc::new(NthBalanceYield {
        selection_key,
        fire_at: 0,
        hits: AtomicU64::new(0),
    });
    conn.execute("BEGIN").unwrap();
    conn.set_yield_injector(Some(counter.clone()));
    conn.execute(BULK_INSERT).unwrap();
    conn.set_yield_injector(None);
    conn.execute("ROLLBACK").unwrap();
    let total_hits = counter.hits.load(Ordering::Acquire);
    assert!(
        total_hits > 4,
        "the bulk insert balanced the CTE table {total_hits} times"
    );

    let injector = Arc::new(NthBalanceYield {
        selection_key,
        fire_at: total_hits / 2 + 1,
        hits: AtomicU64::new(0),
    });
    conn.set_yield_injector(Some(injector.clone()));
    let mut stmt = conn.prepare(BULK_INSERT).unwrap();
    let mut yields = 0;
    loop {
        match stmt.step().unwrap() {
            StepResult::Yield => yields += 1,
            StepResult::IO => stmt._io().step().unwrap(),
            StepResult::Done => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    drop(stmt);
    conn.set_yield_injector(None);

    assert_eq!(yields, 1);
    assert_eq!(injector.hits.load(Ordering::Acquire), total_hits);
    assert_eq!(
        rows(&conn, "SELECT * FROM tree ORDER BY id"),
        rows(&conn, FRESH)
    );
    assert_eq!(
        rows(&conn, "SELECT count(*) FROM tree"),
        vec![vec!["49".to_string()]]
    );
    assert_eq!(
        rows(&conn, "PRAGMA integrity_check"),
        vec![vec!["ok".to_string()]]
    );
}

/// Ten roots, and below them every block `x > 10` has parent `x / 10`.
fn open_ten_thousand_blocks(name: &str) -> Arc<Connection> {
    let conn = open(name);
    conn.execute("CREATE TABLE block(id INTEGER PRIMARY KEY, parent_id INTEGER, content TEXT)")
        .unwrap();
    conn.execute(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 10000) \
         INSERT INTO block SELECT x, CASE WHEN x <= 10 THEN NULL ELSE x / 10 END, 'b' || x FROM c",
    )
    .unwrap();
    conn
}

fn create_path_view(conn: &Arc<Connection>) -> std::time::Duration {
    let started = std::time::Instant::now();
    conn.execute(
        "CREATE MATERIALIZED VIEW block_with_path AS \
         WITH RECURSIVE paths AS ( \
           SELECT id, parent_id, content, '/' || id AS path FROM block WHERE parent_id IS NULL \
           UNION ALL \
           SELECT b.id, b.parent_id, b.content, p.path || '/' || b.id \
           FROM block b JOIN paths p ON b.parent_id = p.id) \
         SELECT * FROM paths",
    )
    .unwrap();
    started.elapsed()
}

#[test]
#[ignore = "timing of a 10 000-block view creation"]
fn create_a_path_view_over_ten_thousand_blocks() {
    let conn = open_ten_thousand_blocks("fixpoint-ten-thousand-blocks.db");
    let elapsed = create_path_view(&conn);
    eprintln!("CREATE of block_with_path over 10 000 blocks took {elapsed:?}");
    assert_eq!(
        rows(&conn, "SELECT count(*) FROM block_with_path"),
        vec![vec!["10000".to_string()]]
    );
    assert!(elapsed < std::time::Duration::from_secs(300));
}

#[test]
#[ignore = "timing of one write to a 10 000-block view"]
fn move_a_thousand_block_subtree_in_a_path_view_over_ten_thousand_blocks() {
    let conn = open_ten_thousand_blocks("fixpoint-move-ten-thousand-blocks.db");
    create_path_view(&conn);
    let started = std::time::Instant::now();
    conn.execute("UPDATE block SET parent_id = 2 WHERE id = 1")
        .unwrap();
    let elapsed = started.elapsed();
    eprintln!("moving a 1000-block subtree in block_with_path took {elapsed:?}");
    assert_eq!(
        rows(
            &conn,
            "SELECT count(*), sum(path LIKE '/2/1%'), sum(length(path)) FROM block_with_path"
        ),
        vec![vec![
            "10000".to_string(),
            "1000".to_string(),
            "136364".to_string()
        ]]
    );
    assert_eq!(
        rows(&conn, "SELECT path FROM block_with_path WHERE id = 1999"),
        vec![vec!["/2/1/19/199/1999".to_string()]]
    );
    assert!(elapsed < std::time::Duration::from_secs(60));
}

fn root_page(conn: &Arc<Connection>, kind: &str, name_pattern: &str) -> i64 {
    let found = rows(
        conn,
        &format!(
            "SELECT rootpage FROM sqlite_schema WHERE type = '{kind}' AND name LIKE '{name_pattern}'"
        ),
    );
    assert_eq!(found.len(), 1, "one {kind} named like {name_pattern}");
    found[0][0].parse().unwrap()
}

#[test]
fn a_join_seeks_the_indexes_of_its_base_tables() {
    let conn = open("join-seeks-indexes.db");
    conn.execute("CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER, v TEXT)")
        .unwrap();
    conn.execute("CREATE TABLE b(id INTEGER PRIMARY KEY, k INTEGER, w TEXT)")
        .unwrap();
    conn.execute("CREATE INDEX a_k ON a(k)").unwrap();
    conn.execute("CREATE INDEX b_k ON b(k)").unwrap();
    conn.execute(
        "CREATE MATERIALIZED VIEW ab AS \
         SELECT a.id AS aid, b.id AS bid, a.v, b.w FROM a JOIN b ON a.k = b.k",
    )
    .unwrap();
    let (rewound, seeked) = conn.materialized_view_maintenance_access("ab").unwrap();
    for table in ["a", "b"] {
        assert!(
            !rewound.contains(&root_page(&conn, "table", table)),
            "maintenance scans {table}"
        );
    }
    for index in ["a_k", "b_k"] {
        assert!(
            seeked.contains(&root_page(&conn, "index", index)),
            "maintenance does not seek {index}"
        );
    }
}

#[test]
fn a_path_view_seeks_the_parent_index_and_its_cte_rows() {
    let conn = open("path-view-seeks.db");
    conn.execute("CREATE TABLE blocks(id INTEGER PRIMARY KEY, parent_id INTEGER, content TEXT)")
        .unwrap();
    conn.execute("CREATE INDEX blocks_parent ON blocks(parent_id)")
        .unwrap();
    conn.execute(format!(
        "CREATE MATERIALIZED VIEW block_with_path AS {PATHS}"
    ))
    .unwrap();
    let (rewound, seeked) = conn
        .materialized_view_maintenance_access("block_with_path")
        .unwrap();
    let cte_rows = root_page(
        &conn,
        "table",
        "__turso_internal_dbsp_state_v%_block_with_path__n%",
    );
    for (name, root) in [
        ("blocks", root_page(&conn, "table", "blocks")),
        ("the CTE rows", cte_rows),
    ] {
        assert!(!rewound.contains(&root), "maintenance scans {name}");
    }
    assert!(
        seeked.contains(&root_page(&conn, "index", "blocks_parent")),
        "maintenance does not seek blocks_parent"
    );
}

const MEASURED_INSERTS: usize = 200;

struct XorShift(u64);

impl XorShift {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn bench_sizes() -> Vec<usize> {
    std::env::var("IVM_BENCH_SIZES")
        .unwrap_or_else(|_| "1000,4000,16000".to_string())
        .split(',')
        .map(|n| n.parse().unwrap())
        .collect()
}

fn insert_in_batches(conn: &Arc<Connection>, table: &str, rows: &[String]) {
    for batch in rows.chunks(500) {
        conn.execute(format!("INSERT INTO {table} VALUES {}", batch.join(",")))
            .unwrap();
    }
}

fn time_each(conn: &Arc<Connection>, statements: &[String]) -> Vec<std::time::Duration> {
    statements
        .iter()
        .map(|sql| {
            let started = std::time::Instant::now();
            conn.execute(sql).unwrap();
            started.elapsed()
        })
        .collect()
}

fn median_p90(mut samples: Vec<std::time::Duration>) -> String {
    samples.sort();
    let at =
        |q: f64| samples[((samples.len() - 1) as f64 * q).round() as usize].as_secs_f64() * 1e3;
    format!("{:9.3} {:9.3}", at(0.5), at(0.9))
}

fn sorted_rows(conn: &Arc<Connection>, sql: &str) -> Vec<Vec<String>> {
    let mut result = rows(conn, sql);
    result.sort();
    result
}

fn report(
    scenario: &str,
    n: usize,
    view: Vec<std::time::Duration>,
    base: Vec<std::time::Duration>,
) {
    eprintln!(
        "IVM-BENCH {scenario:<8} N={n:<6} view median/p90 ms {}  no-view median/p90 ms {}",
        median_p90(view),
        median_p90(base)
    );
}

/// Each table holds `n` rows with `k = id % (n / 4)`, so every key has four rows
/// per side and one new row joins four rows of the other side.
fn join_insert_costs(
    n: usize,
    with_view: bool,
    indexed: bool,
) -> (Vec<std::time::Duration>, Vec<std::time::Duration>) {
    let conn = open(&format!("bench-join-{n}-{with_view}-{indexed}.db"));
    conn.execute("CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER, v TEXT)")
        .unwrap();
    conn.execute("CREATE TABLE b(id INTEGER PRIMARY KEY, k INTEGER, w TEXT)")
        .unwrap();
    if indexed {
        conn.execute("CREATE INDEX a_k ON a(k)").unwrap();
        conn.execute("CREATE INDEX b_k ON b(k)").unwrap();
    }
    const SELECT: &str = "SELECT a.id AS aid, b.id AS bid, a.v, b.w FROM a JOIN b ON a.k = b.k";
    if with_view {
        conn.execute(format!("CREATE MATERIALIZED VIEW ab AS {SELECT}"))
            .unwrap();
    }
    let keys = n / 4;
    let fill = |prefix: &str| -> Vec<String> {
        (1..=n)
            .map(|id| format!("({id}, {}, '{prefix}{id}')", id % keys))
            .collect()
    };
    insert_in_batches(&conn, "a", &fill("v"));
    insert_in_batches(&conn, "b", &fill("w"));
    let single = |table: &str, prefix: &str| -> Vec<String> {
        (n + 1..=n + MEASURED_INSERTS)
            .map(|id| {
                format!(
                    "INSERT INTO {table} VALUES ({id}, {}, '{prefix}{id}')",
                    id % keys
                )
            })
            .collect()
    };
    let into_a = time_each(&conn, &single("a", "v"));
    let into_b = time_each(&conn, &single("b", "w"));
    if with_view {
        assert_eq!(
            sorted_rows(&conn, "SELECT * FROM ab"),
            sorted_rows(&conn, SELECT)
        );
    }
    (into_a, into_b)
}

const PATHS: &str = "WITH RECURSIVE paths AS ( \
       SELECT id, parent_id, content, '/' || id AS path FROM blocks WHERE parent_id IS NULL \
       UNION ALL \
       SELECT b.id, b.parent_id, b.content, p.path || '/' || b.id \
       FROM blocks b JOIN paths p ON b.parent_id = p.id) \
     SELECT * FROM paths";

/// Ten roots; every later row gets a random parent among the earlier rows of depth < 8.
fn recursive_insert_costs(n: usize, with_view: bool, indexed: bool) -> Vec<std::time::Duration> {
    let conn = open(&format!("bench-recursive-{n}-{with_view}-{indexed}.db"));
    conn.execute("CREATE TABLE blocks(id INTEGER PRIMARY KEY, parent_id INTEGER, content TEXT)")
        .unwrap();
    if indexed {
        conn.execute("CREATE INDEX blocks_parent ON blocks(parent_id)")
            .unwrap();
    }
    if with_view {
        conn.execute(format!(
            "CREATE MATERIALIZED VIEW block_with_path AS {PATHS}"
        ))
        .unwrap();
    }
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    let mut open_parents: Vec<usize> = Vec::new();
    let mut depth = vec![0usize; n + MEASURED_INSERTS + 1];
    let mut row = |id: usize| -> String {
        let parent = if id <= 10 {
            None
        } else {
            Some(open_parents[rng.below(open_parents.len())])
        };
        depth[id] = parent.map_or(0, |p| depth[p] + 1);
        if depth[id] < 8 {
            open_parents.push(id);
        }
        let parent = parent.map_or("NULL".to_string(), |p| p.to_string());
        format!("({id}, {parent}, 'b{id}')")
    };
    let fill: Vec<String> = (1..=n).map(&mut row).collect();
    insert_in_batches(&conn, "blocks", &fill);
    let single: Vec<String> = (n + 1..=n + MEASURED_INSERTS)
        .map(|id| format!("INSERT INTO blocks VALUES {}", row(id)))
        .collect();
    let costs = time_each(&conn, &single);
    if with_view {
        assert_eq!(
            sorted_rows(&conn, "SELECT * FROM block_with_path"),
            sorted_rows(&conn, PATHS)
        );
    }
    costs
}

#[test]
#[ignore = "timing of single-row inserts into views over growing tables"]
fn single_row_insert_cost_by_table_size() {
    for n in bench_sizes() {
        for indexed in [true, false] {
            let suffix = if indexed { "+idx" } else { "" };
            let (view_a, view_b) = join_insert_costs(n, true, indexed);
            let (base_a, base_b) = join_insert_costs(n, false, indexed);
            report(&format!("J a{suffix}"), n, view_a, base_a);
            report(&format!("J b{suffix}"), n, view_b, base_b);
            report(
                &format!("R{suffix}"),
                n,
                recursive_insert_costs(n, true, indexed),
                recursive_insert_costs(n, false, indexed),
            );
        }
    }
}
