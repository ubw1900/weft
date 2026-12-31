use anyhow::Result;
use indoc::indoc;
use language_model::{AcpUsage, AcpUsageSource, ModelCallBodies, ModelCallEvent, ModelCallRecord};
use parking_lot::Mutex;
use sqlez::connection::Connection;
use util::ResultExt as _;
use zed_env_vars::ZED_STATELESS;

const COMPRESSION_LEVEL: i32 = 3;

pub(super) struct ModelCallDatabase {
    connection: Mutex<Connection>,
}

impl ModelCallDatabase {
    pub fn open() -> Result<Self> {
        let connection = if *ZED_STATELESS {
            Connection::open_memory(Some("MODEL_CALLS_FALLBACK_DB"))
        } else if cfg!(any(feature = "test-support", test)) {
            let thread = std::thread::current();
            Connection::open_memory(Some(&format!(
                "MODEL_CALLS_{}",
                thread.name().unwrap_or_default()
            )))
        } else {
            let directory = paths::model_calls_dir();
            std::fs::create_dir_all(&directory)?;
            Connection::open_file(&directory.join("model_calls.db").to_string_lossy())
        };

        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS calls (
                id TEXT PRIMARY KEY,
                created_at INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS call_bodies (
                call_id TEXT PRIMARY KEY,
                request BLOB NOT NULL,
                response BLOB NOT NULL
            );
        "})?()?;
        // sqlez prepares a whole query before running it, so the index needs its own
        // query: it can't be prepared until `calls` exists.
        connection.exec("CREATE INDEX IF NOT EXISTS calls_created_at ON calls (created_at)")?()?;

        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    /// Drops expired calls, then returns the rest, newest first.
    pub fn load_calls(&self, cutoff_ms: i64) -> Result<Vec<ModelCallRecord>> {
        let connection = self.connection.lock();
        Self::prune(&connection, cutoff_ms)?;
        let rows =
            connection.select::<String>("SELECT data FROM calls ORDER BY created_at DESC, rowid DESC")?()?;
        Ok(rows
            .iter()
            .filter_map(|row| serde_json::from_str::<ModelCallRecord>(row).log_err())
            .map(|mut record| {
                if record.acp_usage.is_some() {
                    return record;
                }
                let source = if record.acp_generation.is_some() {
                    AcpUsageSource::GenMetadata
                } else if record.provider_id == "antigravity-acp" {
                    AcpUsageSource::Prompt
                } else {
                    return record;
                };
                // Legacy generations stored the full prompt, but Antigravity's turn
                // summaries already excluded cached tokens. Prefer the recorded totals.
                if let Some(input) = record.input_tokens {
                    let includes_cache = match (record.total_tokens, record.output_tokens) {
                        (Some(total), Some(output)) if total > 0 => {
                            input.checked_add(output) == Some(total)
                        }
                        _ => source == AcpUsageSource::GenMetadata,
                    };
                    if includes_cache {
                        let cached = source
                            .cached_input_tokens(record.cache_read_tokens, record.cache_write_tokens);
                        if let Some(uncached) = input.checked_sub(cached) {
                            record.input_tokens = Some(uncached);
                        }
                    }
                }
                record.acp_usage = Some(AcpUsage {
                    source,
                    ..Default::default()
                });
                record
            })
            .collect())
    }

    pub fn save_calls(&self, events: &mut [ModelCallEvent], prune_before: Option<i64>) -> Result<()> {
        // Never hold the SQLite writer lock while compressing a transcript.
        let mut rows = Vec::new();
        let mut transcripts = Vec::new();
        for event in events {
            let ModelCallEvent::Finished { record, bodies } = event else { continue };
            let id = record.id.as_str();
            rows.push((id, record.created_at_ms, serde_json::to_string(record)?));
            if let Some(bodies) = bodies.take() {
                transcripts.push((
                    id,
                    zstd::encode_all(&bodies.request[..], COMPRESSION_LEVEL)?,
                    zstd::encode_all(&bodies.response[..], COMPRESSION_LEVEL)?,
                ));
            }
        }
        let connection = self.connection.lock();
        connection.with_savepoint("save_model_calls", || {
            let mut save = connection.exec_bound::<(&str, i64, String)>(indoc! {"
                INSERT OR REPLACE INTO calls (id, created_at, data) VALUES (?1, ?2, ?3)
            "})?;
            for row in rows {
                save(row)?;
            }
            if !transcripts.is_empty() {
                let mut save = connection.exec_bound::<(&str, Vec<u8>, Vec<u8>)>(indoc! {"
                    INSERT OR REPLACE INTO call_bodies (call_id, request, response)
                    VALUES (?1, ?2, ?3)
                "})?;
                for transcript in transcripts {
                    save(transcript)?;
                }
            }
            if let Some(cutoff_ms) = prune_before {
                Self::prune(&connection, cutoff_ms)?;
            }
            Ok(())
        })
    }

    pub fn load_bodies(&self, call_id: String) -> Result<Option<ModelCallBodies>> {
        let row = self
            .connection
            .lock()
            .select_row_bound::<String, (Vec<u8>, Vec<u8>)>(indoc! {"
                SELECT request, response FROM call_bodies WHERE call_id = ?
            "})?(call_id)?;
        row.map(|(request, response)| -> Result<_> {
            Ok(ModelCallBodies {
                request: zstd::decode_all(&request[..])?,
                response: zstd::decode_all(&response[..])?,
            })
        })
        .transpose()
    }

    /// Deletes every call and returns the file's space to the system. Pruning
    /// skips `VACUUM` because SQLite reuses the pages it frees.
    pub fn clear(&self) -> Result<()> {
        let connection = self.connection.lock();
        connection.exec("DELETE FROM call_bodies; DELETE FROM calls;")?()?;
        connection.exec("VACUUM")?()
    }

    fn prune(connection: &Connection, cutoff_ms: i64) -> Result<()> {
        connection.exec_bound::<i64>(indoc! {"
            DELETE FROM call_bodies
            WHERE call_id IN (SELECT id FROM calls WHERE created_at < ?)
        "})?(cutoff_ms)?;
        connection.exec_bound::<i64>("DELETE FROM calls WHERE created_at < ?")?(cutoff_ms)
    }
}
