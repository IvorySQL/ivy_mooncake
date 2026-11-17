use crate::drop_tracking::queue_drop;
use crate::utils::{rpc, DATABASE};
use core::ffi::CStr;
use native_tls::TlsConnector;
use pgrx::{direct_function_call, prelude::*};
use postgres::config::Host;
use postgres::Client;
use postgres_native_tls::MakeTlsConnector;

#[pg_extern(sql = "
CREATE PROCEDURE mooncake.create_snapshot(dst text) LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
")]
fn create_snapshot(dst: &str) {
    let dst = parse_table(dst).moonlink_name();
    let lsn = unsafe { pgrx::pg_sys::XactLastCommitEnd };
    rpc!(moonlink_rpc::create_snapshot, DATABASE.clone(), dst, lsn)
        .unwrap_or_else(|e| error!("mooncake.create_snapshot failed: {e}"));
}

#[pg_extern(sql = "
CREATE PROCEDURE mooncake.create_table(dst text, src text, src_uri text DEFAULT NULL, table_config json DEFAULT NULL) LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
")]
fn create_table(dst: &str, src: &str, src_uri: Option<&str>, table_config: Option<&str>) {
    let dst = parse_table(dst);
    let src = parse_table(src);
    let dst_uri = get_loopback_uri();
    let src_uri = src_uri.unwrap_or(&dst_uri).to_owned();
    let mut client = create_mooncake_table(&dst.quoted(), &dst_uri, &src.quoted(), &src_uri);
    let created_oid = relation_oid(&mut client, &dst.quoted());
    let table_config = table_config.unwrap_or("{}").to_owned();
    let result = remove_orphan(&dst).and_then(|cleanup_error| {
        rpc!(
            moonlink_rpc::create_table,
            DATABASE.clone(),
            dst.moonlink_name(),
            src.moonlink_name(),
            src_uri,
            table_config
        )
        .map_err(|e| match cleanup_error {
            Some(cleanup_error) => format!("{e} (removing it first failed: {cleanup_error})"),
            None => e.to_string(),
        })
    });
    if let Err(e) = result {
        // Otherwise the new mirror table stays readable while moonlink has no table, or a stale one, behind it. The
        // table is created on a separate connection, so another session may have replaced it by now: drop it only if
        // the name still refers to the table this call created.
        if created_oid.is_some() && relation_oid(&mut client, &dst.quoted()) == created_oid {
            if let Err(drop_error) = client.simple_query(&format!("DROP TABLE {}", dst.quoted())) {
                warning!(
                    "could not drop {} after the failed create_table: {drop_error}",
                    dst.quoted()
                );
            }
        } else {
            warning!(
                "did not drop {} after the failed create_table: it is not the table this call created",
                dst.quoted()
            );
        }
        error!("mooncake.create_table failed: {e}");
    }
}

/// The Postgres mirror table was just created, so its name was free: anything moonlink still has registered under
/// it was left behind by a DROP that moonlink never saw (moonlink was down, `DROP EXTENSION ... CASCADE`, or
/// `session_replication_role = replica`). Re-registering would fail, or leave the new table reading the old one.
///
/// Fails only when moonlink is unreachable. A server-side error is returned as `Ok(Some(error))` for the caller to
/// mention if `CreateTable` fails too: moonlink refuses to register a key that is still taken, so `CreateTable` then
/// decides, and an orphan can never end up behind the new table.
fn remove_orphan(dst: &TableName) -> Result<Option<String>, String> {
    match rpc!(
        moonlink_rpc::drop_table,
        DATABASE.clone(),
        dst.moonlink_name()
    ) {
        Ok(_) => Ok(None),
        Err(e) if e.is_unreachable() => Err(e.to_string()),
        Err(e) => Ok(Some(e.to_string())),
    }
}

#[pg_extern(sql = "
CREATE FUNCTION mooncake_drop_trigger() RETURNS event_trigger LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
CREATE EVENT TRIGGER mooncake_drop_trigger ON sql_drop EXECUTE FUNCTION mooncake_drop_trigger();
")]
fn drop_trigger() {
    Spi::connect(|client| {
        let get_dropped_tables_query = "SELECT objid::int8 FROM pg_event_trigger_dropped_objects() WHERE object_type = 'table'";
        let dropped_tables = client
            .select(get_dropped_tables_query, None, &[])
            .expect("error reading dropped objects");
        for dropped_table in dropped_tables {
            let relid: i64 = dropped_table
                .get(1)
                .expect("error reading dropped table")
                .expect("error reading dropped table");
            queue_drop(pg_sys::Oid::from(relid as u32));
        }
    });
}

#[pg_extern(sql = "
CREATE FUNCTION mooncake.list_tables() RETURNS TABLE (
    \"table\" text,
    commit_lsn pg_lsn,
    flush_lsn pg_lsn,
    iceberg_warehouse_location text
) LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
")]
fn list_tables() -> TableIterator<
    'static,
    (
        name!(table, String),
        name!(commit_lsn, i64),
        name!(flush_lsn, Option<i64>),
        name!(iceberg_warehouse_location, String),
    ),
> {
    let tables = rpc!(moonlink_rpc::list_tables)
        .unwrap_or_else(|e| error!("mooncake.list_tables failed: {e}"));
    TableIterator::new(
        tables
            .into_iter()
            .filter(|table| table.database == *DATABASE)
            .map(|table| {
                (
                    table.table,
                    table.commit_lsn as i64,
                    table.flush_lsn.map(|lsn| lsn as i64),
                    table.iceberg_warehouse_location,
                )
            }),
    )
}

#[pg_extern(sql = "
CREATE PROCEDURE mooncake.optimize_table(dst text, mode text) LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
")]
fn optimize_table(dst: &str, mode: &str) {
    let dst = parse_table(dst).moonlink_name();
    rpc!(
        moonlink_rpc::optimize_table,
        DATABASE.clone(),
        dst,
        mode.to_owned()
    )
    .unwrap_or_else(|e| error!("mooncake.optimize_table failed: {e}"));
}

pub(crate) struct TableName {
    pub(crate) schema: String,
    pub(crate) table: String,
}

impl TableName {
    /// Unquoted `schema.table`: the key moonlink registers the table under. duckdb_mooncake looks tables up
    /// by unquoted `schema.table` too, and moonlink's Postgres connector splits source names on '.'.
    pub(crate) fn moonlink_name(&self) -> String {
        format!("{}.{}", self.schema, self.table)
    }

    /// Quoted form for SQL that pg_mooncake runs itself.
    fn quoted(&self) -> String {
        spi::quote_qualified_identifier(&self.schema, &self.table)
    }
}

/// Parses a possibly qualified table name with Postgres' identifier rules: unquoted names are downcased (ASCII
/// only, as Postgres does in multibyte encodings), quoted ones keep their case, and each part is truncated to
/// NAMEDATALEN - 1 bytes. An unqualified name gets the current schema.
fn parse_table(input: &str) -> TableName {
    let parts: Vec<String> = unsafe {
        direct_function_call(
            pg_sys::parse_ident,
            &[input.into_datum(), true.into_datum()],
        )
    }
    .unwrap_or_else(|| error!("invalid table name: {input}"));
    let mut parts = parts.into_iter().map(truncate_identifier);
    let (schema, table) = match (parts.next(), parts.next(), parts.next()) {
        (Some(table), None, None) => {
            let schema: &CStr =
                unsafe { direct_function_call(pg_sys::current_schema, &[]).unwrap() };
            (schema.to_str().unwrap().to_owned(), table)
        }
        (Some(schema), Some(table), None) => (schema, table),
        _ => error!("invalid table name, expected [schema.]table: {input}"),
    };
    // moonlink splits source names on '.'.
    if schema.contains('.') || table.contains('.') {
        error!("identifiers containing '.' are not supported: {input}");
    }
    TableName { schema, table }
}

/// Same as Postgres' truncate_identifier(): clip to NAMEDATALEN - 1 bytes on a character boundary.
fn truncate_identifier(ident: String) -> String {
    let max = pg_sys::NAMEDATALEN as usize - 1;
    if ident.len() <= max {
        return ident;
    }
    let len =
        unsafe { pg_sys::pg_mbcliplen(ident.as_ptr().cast(), ident.len() as i32, max as i32) };
    let truncated = ident[..len as usize].to_owned();
    notice!("identifier \"{ident}\" will be truncated to \"{truncated}\"");
    truncated
}

fn get_loopback_uri() -> String {
    let hosts = unsafe { CStr::from_ptr(pg_sys::Unix_socket_directories) };
    let host = hosts.to_str().unwrap().split(",").next().unwrap().trim();
    let port: i32 = unsafe { pg_sys::PostPortNumber };
    let user = unsafe { CStr::from_ptr(pg_sys::GetUserNameFromId(pg_sys::GetUserId(), false)) };
    let user = user.to_str().unwrap();
    format!(
        "postgresql:///{}?host={}&port={port}&user={}",
        uri_encode(&DATABASE),
        uri_encode(host),
        uri_encode(user)
    )
}

fn uri_encode(input: &str) -> String {
    // Percent-encodes all but RFC 3986's unreserved characters (https://www.rfc-editor.org/rfc/rfc3986#section-2.3).
    const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut result = String::with_capacity(input.len() * 3);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                result.push(byte as char)
            }
            _ => {
                result.push('%');
                result.push(HEX_DIGITS[(byte >> 4) as usize] as char);
                result.push(HEX_DIGITS[(byte & 15) as usize] as char);
            }
        }
    }
    result
}

/// IvorySQL: the loopback URI targets the PG-mode port, so the new session
/// defaults to `ivorysql.compatible_mode = pg` even on an Oracle-mode
/// cluster. Oracle types emitted by format_type (number, varchar2, clob)
/// then fail to resolve in the CREATE TABLE. Propagate the calling
/// session's mode so DDL built from Oracle-typed tables works.
fn propagate_compatible_mode(client: &mut Client) {
    // Read the GUC via the read-only SPI path. `Spi::get_one` routes through
    // `SpiClient::update`, whose `mark_mutable` assigns the calling backend a
    // real transaction id. That xid deadlocks create_table: the moonlink RPC
    // issued later blocks on CREATE_REPLICATION_SLOT ... USE_SNAPSHOT, whose
    // snapshot builder waits for every in-progress write xact — including
    // ours — while we sit in block_on waiting for that same RPC to return.
    let mode = Spi::connect(|client| {
        client
            .select(
                "SELECT current_setting('ivorysql.compatible_mode', true)",
                Some(1),
                &[],
            )?
            .first()
            .get_one::<String>()
    });
    if let Ok(Some(mode)) = mode {
        if mode == "oracle" {
            client
                .simple_query("SET ivorysql.compatible_mode TO oracle")
                .expect("error setting ivorysql.compatible_mode");
        }
    }
}

/// The oid `quoted_name` currently refers to on `client`'s server, if any.
fn relation_oid(client: &mut Client, quoted_name: &str) -> Option<i64> {
    client
        .query_one("SELECT to_regclass($1)::oid::int8", &[&quoted_name])
        .ok()
        .and_then(|row| row.get(0))
}

/// Creates the Postgres mirror table and returns the connection it was created on.
fn create_mooncake_table(dst: &str, dst_uri: &str, src: &str, src_uri: &str) -> Client {
    let tls_connector = TlsConnector::new()
        .unwrap_or_else(|e| error!("mooncake.create_table failed: could not set up TLS: {e}"));
    let make_tls_connector = MakeTlsConnector::new(tls_connector);
    let connect = |uri: &str, server: &str| {
        Client::connect(uri, make_tls_connector.clone()).unwrap_or_else(|e| {
            error!(
                "mooncake.create_table failed: could not connect to {}: {}",
                describe_server(uri, server),
                libpq_cause(&e)
            )
        })
    };
    let mut client = connect(src_uri, "the source server");
    propagate_compatible_mode(&mut client);

    let get_columns_query = format!(
        "SELECT string_agg(
                format(
                '%I %s%s',
                attname,
                format_type(atttypid, atttypmod),
                CASE WHEN attnotnull THEN ' NOT NULL' ELSE '' END
            ),
            ', ' ORDER BY attnum
        )
        FROM pg_attribute
        WHERE attrelid = '{}'::regclass::oid AND attnum > 0 AND NOT attisdropped",
        src.replace("'", "''")
    );
    let columns: String = client
        .query_one(&get_columns_query, &[])
        .unwrap_or_else(|e| {
            error!(
                "mooncake.create_table failed: could not read the columns of {src}: {}",
                libpq_cause(&e)
            )
        })
        .get(0);

    if dst_uri != src_uri {
        client = connect(dst_uri, "this server");
        propagate_compatible_mode(&mut client);
    }

    let create_table_query = format!("CREATE TABLE {dst} ({columns}) USING mooncake");
    client
        .simple_query(&create_table_query)
        .unwrap_or_else(|e| {
            error!(
                "mooncake.create_table failed: could not create {dst}: {}",
                libpq_cause(&e)
            )
        });
    client
}

/// The server's message for an error the server reported, else the client-side error.
fn libpq_cause(e: &postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => db.message().to_owned(),
        None => e.to_string(),
    }
}

/// `server`, with the host, port, database and user that `uri` names. The connection string itself is never shown: it
/// may contain a password.
fn describe_server(uri: &str, server: &str) -> String {
    let Ok(config) = uri.parse::<postgres::Config>() else {
        return server.to_owned();
    };
    let join = |parts: Vec<String>| parts.join(",");
    let mut fields = Vec::new();
    let hosts = config
        .get_hosts()
        .iter()
        .map(|host| match host {
            Host::Tcp(host) => host.clone(),
            Host::Unix(path) => path.display().to_string(),
        })
        .collect::<Vec<_>>();
    if !hosts.is_empty() {
        fields.push(format!("host={}", join(hosts)));
    }
    let ports = config
        .get_ports()
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>();
    if !ports.is_empty() {
        fields.push(format!("port={}", join(ports)));
    }
    if let Some(dbname) = config.get_dbname() {
        fields.push(format!("dbname={dbname}"));
    }
    if let Some(user) = config.get_user() {
        fields.push(format!("user={user}"));
    }
    if fields.is_empty() {
        server.to_owned()
    } else {
        format!("{server} ({})", fields.join(" "))
    }
}

/// Diagnostic helper for moonlink bgworker liveness.
///
/// Returns a JSON object combining the GUC value with filesystem-level
/// evidence of whether the bgworker is actually running. Useful when
/// `SHOW pg_mooncake.enable_bgworker` reports `on` but mirror operations
/// still fail because the bgworker died or never bound the socket.
#[cfg(feature = "bgworker")]
#[pg_extern(sql = "
CREATE FUNCTION mooncake.bgworker_status() RETURNS json LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
")]
fn bgworker_status() -> pgrx::Json {
    use std::os::unix::net::UnixStream as StdUnixStream;
    use std::time::Duration;

    let guc_enabled = crate::guc::ENABLE_BGWORKER.get();

    let socket_path = crate::data_directory::socket_path();
    let socket_exists = std::path::Path::new(&socket_path).exists();

    // Probe connect with a tight timeout so we never block PG backend on
    // a hung socket. `connect_timeout` is on `SocketAddr` for std streams
    // but UnixStream needs the raw socket(2)+connect(2) sequence; a plain
    // `connect()` returns immediately for Unix sockets either way (no
    // resolution / handshake), so we just check the result.
    let socket_listening = if socket_exists {
        // Wrap in a thread so a misbehaving server doesn't block us.
        // For Unix sockets `connect()` itself doesn't block on protocol,
        // so this is just defense-in-depth.
        let path = socket_path.to_string();
        let handle = std::thread::spawn(move || StdUnixStream::connect(&path).is_ok());
        // 250ms ceiling, then give up if probe stalled.
        let start = std::time::Instant::now();
        loop {
            if handle.is_finished() {
                break handle.join().unwrap_or(false);
            }
            if start.elapsed() > Duration::from_millis(250) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    } else {
        false
    };

    pgrx::Json(serde_json::json!({
        "guc_enabled": guc_enabled,
        "socket_path": socket_path,
        "socket_exists": socket_exists,
        "socket_listening": socket_listening,
    }))
}

/// Enumerate moonlink_slot_* replication slots and flag orphans.
///
/// A slot is considered orphan when:
/// - it lives in the current database, AND
/// - that database has zero tables using the mooncake table access method
///   (so no mirror table could possibly reference it).
///
/// Slots belonging to other databases are reported with NULL counts and
/// is_orphan=false because their mooncake AM table count is not visible
/// from this connection.
///
/// Usage:
///   SELECT * FROM mooncake.list_orphan_slots();
///   SELECT * FROM mooncake.list_orphan_slots() WHERE is_orphan;
///
/// Pair with `SELECT pg_drop_replication_slot(slot_name) ...` to clean up.
#[pg_extern(sql = "
CREATE FUNCTION mooncake.list_orphan_slots() RETURNS TABLE(
    slot_name text,
    slot_database text,
    mirror_tables_count integer,
    is_orphan boolean
) LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
")]
fn list_orphan_slots() -> TableIterator<
    'static,
    (
        name!(slot_name, String),
        name!(slot_database, Option<String>),
        name!(mirror_tables_count, Option<i32>),
        name!(is_orphan, bool),
    ),
> {
    let rows: Vec<(String, Option<String>, Option<i32>, bool)> = Spi::connect(|client| {
        let q = "
            WITH local_mooncake_count AS (
                SELECT count(*)::int AS cnt
                FROM pg_class c
                JOIN pg_am a ON c.relam = a.oid
                WHERE a.amname = 'mooncake'
            )
            SELECT
                s.slot_name::text AS slot_name,
                s.database::text AS slot_database,
                CASE WHEN s.database = current_database()
                     THEN lm.cnt
                     ELSE NULL
                END AS mirror_tables_count,
                CASE WHEN s.database = current_database() AND lm.cnt = 0
                     THEN true
                     ELSE false
                END AS is_orphan
            FROM pg_replication_slots s
            CROSS JOIN local_mooncake_count lm
            WHERE s.slot_name LIKE 'moonlink_slot_%'
            ORDER BY s.slot_name
        ";

        client
            .select(q, None, &[])
            .expect("error querying moonlink slots")
            .map(|row| {
                let slot_name: String = row
                    .get(1)
                    .expect("error reading slot_name")
                    .expect("slot_name is null");
                let slot_database: Option<String> =
                    row.get(2).expect("error reading slot_database");
                let mirror_tables_count: Option<i32> =
                    row.get(3).expect("error reading mirror_tables_count");
                let is_orphan: bool = row
                    .get(4)
                    .expect("error reading is_orphan")
                    .unwrap_or(false);
                (slot_name, slot_database, mirror_tables_count, is_orphan)
            })
            .collect()
    });

    TableIterator::new(rows.into_iter())
}

/// Force-drop orphan moonlink replication slots in the current database.
///
/// For each `moonlink_slot_*` whose database is the current database AND
/// the database has zero mooncake-AM tables:
///   1. Terminate the active client (if any) via pg_terminate_backend,
///      since pg_drop_replication_slot refuses to drop an active slot.
///   2. Drop the slot via pg_drop_replication_slot.
///   3. After processing slots, drop `moonlink_pub` if it still exists
///      and there are no mooncake tables remaining (best-effort, ignored
///      on failure).
///
/// Intended use: right after `CREATE EXTENSION pg_mooncake CASCADE` on a
/// database where a prior install left behind orphan slots. Calling this
/// before the moonlink bgworker has a chance to attach to the old slot
/// avoids the recovery panic loop.
///
/// Returns one row per slot acted on. The `publication_dropped` column
/// is true only on the LAST row, reflecting whether moonlink_pub was
/// also cleaned. If no orphans existed but the publication did, a single
/// synthetic row with empty `slot_name` is emitted.
#[pg_extern(sql = "
CREATE FUNCTION mooncake.drop_orphan_slots() RETURNS TABLE(
    slot_name text,
    terminated_active_pid integer,
    publication_dropped boolean
) LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
")]
fn drop_orphan_slots() -> TableIterator<
    'static,
    (
        name!(slot_name, String),
        name!(terminated_active_pid, Option<i32>),
        name!(publication_dropped, bool),
    ),
> {
    let rows: Vec<(String, Option<i32>, bool)> = Spi::connect_mut(|client| {
        // 1) Decide whether this database has any mooncake-AM tables.
        let no_mooncake_tables: bool = client
            .select(
                "SELECT count(*)::int = 0
                 FROM pg_class c JOIN pg_am a ON c.relam = a.oid
                 WHERE a.amname = 'mooncake'",
                None,
                &[],
            )
            .expect("checking mooncake tables")
            .first()
            .get::<bool>(1)
            .expect("reading no_mooncake_tables")
            .unwrap_or(false);

        // 2) Pull the orphan slot list with active_pid for termination.
        let orphans: Vec<(String, Option<i32>)> = if no_mooncake_tables {
            client
                .select(
                    "SELECT slot_name::text, active_pid
                     FROM pg_replication_slots
                     WHERE slot_name LIKE 'moonlink_slot_%'
                       AND database = current_database()",
                    None,
                    &[],
                )
                .expect("listing orphan slots")
                .map(|row| {
                    let name: String = row
                        .get(1)
                        .expect("reading slot_name")
                        .expect("slot_name is null");
                    let active_pid: Option<i32> = row.get(2).expect("reading active_pid");
                    (name, active_pid)
                })
                .collect()
        } else {
            // Database still has mooncake tables — refuse to nuke slots.
            Vec::new()
        };

        let mut out: Vec<(String, Option<i32>, bool)> = Vec::new();
        let total = orphans.len();

        for (i, (slot, active_pid)) in orphans.into_iter().enumerate() {
            // Terminate the active replication client first if needed.
            if let Some(pid) = active_pid {
                let _ = client.update(
                    &format!("SELECT pg_terminate_backend({pid})"),
                    None,
                    &[],
                );
            }

            // Drop the slot. Use quote_literal-style format to avoid SQL
            // injection — slot_name is constrained by the LIKE filter, but
            // be defensive in case someone wedges a weird identifier.
            let drop_sql = format!(
                "SELECT pg_drop_replication_slot({})",
                quote_string_literal(&slot),
            );
            if let Err(e) = client.update(&drop_sql, None, &[]) {
                pgrx::warning!("failed to drop slot {}: {}", slot, e);
            }

            // On the last orphan, also drop the publication if it exists
            // (only safe when no mooncake tables remain, which is already
            // implied by no_mooncake_tables=true).
            let is_last = i == total - 1;
            let publication_dropped = if is_last {
                attempt_drop_publication(client)
            } else {
                false
            };

            out.push((slot, active_pid, publication_dropped));
        }

        // Edge case: no orphan slots but publication still lingers.
        if out.is_empty() && no_mooncake_tables {
            if attempt_drop_publication(client) {
                out.push((String::new(), None, true));
            }
        }

        out
    });

    TableIterator::new(rows.into_iter())
}

/// Helper: drop `moonlink_pub` if present; return whether it was dropped.
fn attempt_drop_publication(client: &mut pgrx::spi::SpiClient<'_>) -> bool {
    let exists: bool = client
        .select(
            "SELECT count(*)::int > 0 FROM pg_publication WHERE pubname = 'moonlink_pub'",
            None,
            &[],
        )
        .map(|t| {
            t.first()
                .get::<bool>(1)
                .ok()
                .flatten()
                .unwrap_or(false)
        })
        .unwrap_or(false);

    if exists {
        if let Err(e) = client.update("DROP PUBLICATION IF EXISTS moonlink_pub", None, &[]) {
            pgrx::warning!("failed to drop publication moonlink_pub: {}", e);
            false
        } else {
            true
        }
    } else {
        false
    }
}

/// Minimal single-quote escaping for `pg_drop_replication_slot('<slot>')`.
fn quote_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
    out
}
