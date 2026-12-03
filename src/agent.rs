use anyhow::Result;
use atomik_worker::{EventRecord, WorkerClient};
use rusqlite::{Connection, params};
use serde_json::json;

use crate::{BROKER, Grant};

fn open_receipts(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS receipts (
        event_id TEXT PRIMARY KEY, listener_id TEXT NOT NULL, received_at TEXT NOT NULL
    )",
    )?;
    Ok(())
}

// Replace this handler with local agent work. The receipt commits before the broker ACK.
fn handle(db: &Connection, event: &EventRecord) -> Result<bool> {
    Ok(db.execute(
        "INSERT INTO receipts VALUES (?1,?2,?3) ON CONFLICT(event_id) DO NOTHING",
        params![event.event_id, event.listener_id, event.received_at],
    )? == 1)
}

#[tokio::main(flavor = "current_thread")]
pub async fn run(grant: Grant) -> Result<()> {
    let client = WorkerClient::new(BROKER.parse()?, &grant.token)?;
    let db = Connection::open("/data/receipts.db")?;
    open_receipts(&db)?;
    println!("Placeholder ready; waiting for Atomik events");
    loop {
        if let Some(claim) = client.wait_and_claim(60, 30_000).await? {
            let inserted = handle(&db, &claim.record)?;
            client.acknowledge(&claim).await?;
            println!(
                "{}",
                json!({"event_id":claim.record.event_id,"outcome":"recorded","already_recorded":!inserted})
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atomik_worker::{EventData, RECORD_VERSION};

    #[test]
    fn redelivery_is_one_durable_receipt() -> Result<()> {
        let db = Connection::open_in_memory()?;
        open_receipts(&db)?;
        let event = EventRecord {
            schema_version: RECORD_VERSION,
            event_id: "one".into(),
            listener_id: "fixture".into(),
            received_at: "now".into(),
            delivery_id: None,
            data: EventData::Webhook,
            missing_fields: vec![],
            truncated_fields: vec![],
        };
        assert!(handle(&db, &event)?);
        assert!(!handle(&db, &event)?);
        assert_eq!(
            db.query_row("SELECT count(*) FROM receipts", [], |r| r.get::<_, i64>(0))?,
            1
        );
        Ok(())
    }
}
