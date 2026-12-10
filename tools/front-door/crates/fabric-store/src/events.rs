use crate::*;
use provenant_records::{RecordHeader, lane_contract::ObservationEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Note,
    MailSent,
    MailRead,
    RunChanged,
    CustodyChanged,
    Observation,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub header: RecordHeader,
    pub project: ProjectId,
    pub actor: Option<ActorId>,
    pub kind: EventKind,
    pub entity: Option<String>,
    pub detail: String,
    pub at: WallTime,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub seq: i64,
    pub record: EventRecord,
}

pub(crate) fn append(
    tx: &rusqlite::Connection,
    record: &EventRecord,
    dedup: Option<&str>,
) -> Result<i64> {
    text(&record.detail, "event detail")?;
    if let Some(key) = dedup {
        text(key, "dedup key")?;
    }
    let bytes = encode(record)?;
    if let Some(key) = dedup
        && let Some((seq, previous)) = tx
            .query_row(
                "SELECT seq,substr(record,1,?3) FROM events WHERE project=?1 AND dedup=?2",
                params![record.project.to_string(), key, MAX_RECORD_READ_BYTES],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?
    {
        if previous != bytes {
            return Err(Error::Conflict);
        }
        return Ok(seq);
    }
    tx.execute(
        "INSERT INTO events(project,dedup,record) VALUES(?,?,?)",
        params![record.project.to_string(), dedup, bytes],
    )?;
    Ok(tx.last_insert_rowid())
}
pub(crate) fn event(
    project: ProjectId,
    actor: Option<ActorId>,
    kind: EventKind,
    entity: Option<String>,
    detail: String,
    at: WallTime,
) -> EventRecord {
    EventRecord {
        extra: Default::default(),
        header: RecordHeader::V1,
        project,
        actor,
        kind,
        entity,
        detail,
        at,
    }
}
pub(crate) fn append_observation(
    tx: &rusqlite::Connection,
    observation: &ObservationEvent,
    at: WallTime,
) -> Result<i64> {
    if observation.cursor.seq != 0 {
        return Err(Error::Invalid("unassigned observation cursor"));
    }
    text(&observation.id, "observation identity")?;
    let detail = String::from_utf8(encode(observation)?)
        .map_err(|_| Error::Invalid("observation encoding"))?;
    let record = event(
        observation.cursor.project,
        None,
        EventKind::Observation,
        None,
        detail,
        at,
    );
    let dedup = format!("observation:{}", observation.id);
    append(tx, &record, Some(&dedup))
}
/// The graph, attempt and pull requests an observation concerns.
pub(crate) fn observation_subjects(observation: &ObservationEvent) -> Vec<String> {
    use provenant_os::changes::observed;
    let detail = &observation.detail;
    let mut subjects = Vec::new();
    subjects.extend(observation.lineage.attempt.map(observed::attempt));
    subjects.extend(detail["graph"].as_str().map(observed::graph));
    if let Some(repository) = detail["repository"].as_str() {
        let numbers = detail["number"].as_u64().into_iter().chain(
            detail["pull_requests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|number| number.as_u64()),
        );
        subjects.extend(numbers.map(|number| observed::pull_request(repository, number)));
    }
    subjects
}

impl Store {
    /// Index a source observation. The source supplies a stable identity and
    /// timestamp; the store assigns the project cursor on replay.
    pub fn append_observation(
        &self,
        observation: &ObservationEvent,
        at: WallTime,
        request: &Request<'_>,
    ) -> Result<i64> {
        let seq = self.write(request, SILENT, |tx| {
            append_observation(tx, observation, at)
        })?;
        self.observed(&[observation_subjects(observation)]);
        Ok(seq)
    }

    /// Wake the waiters on each subject. Called after the commit that recorded
    /// their observation, so a woken reader finds it.
    pub(crate) fn observed(&self, subjects: &[Vec<String>]) {
        provenant_os::changes::observed::touch(self.state_root.as_path(), &subjects.concat());
    }

    /// Latest project observation cursor, captured before a subscriber reconciles.
    pub fn observation_tip(&self, project: ProjectId, request: &Request<'_>) -> Result<i64> {
        request.check()?;
        Ok(self.db.query_row(
            "SELECT coalesce(max(seq),0) FROM events WHERE project=?1 AND json_extract(CAST(record AS TEXT),'$.kind')='observation'",
            params![project.to_string()], |row| row.get(0),
        )?)
    }

    /// Replay only observation records, in store sequence order. Repeating a
    /// read from the last acknowledged cursor can redeliver the last event.
    pub fn observations(
        &self,
        project: ProjectId,
        after: i64,
        limit: u64,
        request: &Request<'_>,
    ) -> Result<Page<ObservationEvent>> {
        request.check()?;
        let limit = page(after, limit)?;
        let mut statement = self.db.prepare(
            "SELECT substr(record,1,?4),seq FROM events WHERE project=?1 AND seq>?2 AND json_extract(CAST(record AS TEXT),'$.kind')='observation' ORDER BY seq LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![project.to_string(), after, limit, MAX_RECORD_READ_BYTES],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let rows = bounded_rows(rows, |bytes, seq| {
            let record: EventRecord = decode(&bytes)?;
            let mut observation: ObservationEvent = decode(record.detail.as_bytes())?;
            if observation.cursor.project != project || observation.cursor.seq != 0 {
                return Err(Error::Invalid("stored observation cursor"));
            }
            observation.cursor.seq = seq;
            Ok(observation)
        })?;
        Ok(Page {
            extra: Default::default(),
            items: rows.items,
            truncated: rows.truncated,
        })
    }

    pub fn note(
        &self,
        record: &EventRecord,
        dedup: Option<&str>,
        request: &Request<'_>,
    ) -> Result<i64> {
        if record.kind != EventKind::Note {
            return Err(Error::Invalid("note kind"));
        }
        self.write(request, VISIBLE, |tx| append(tx, record, dedup))
    }
    /// Read-only replay. The final returned seq is the next `after` value.
    pub fn events(
        &self,
        project: ProjectId,
        after: i64,
        limit: u64,
        request: &Request<'_>,
    ) -> Result<Page<Event>> {
        request.check()?;
        let limit = page(after, limit)?;
        let mut statement = self.db.prepare(
            "SELECT substr(record,1,?4),seq FROM events WHERE project=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![project.to_string(), after, limit, MAX_RECORD_READ_BYTES],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let rows = bounded_rows(rows, |bytes, seq| {
            Ok(Event {
                extra: Default::default(),
                seq,
                record: decode(&bytes)?,
            })
        })?;
        Ok(Page {
            extra: Default::default(),
            items: rows.items,
            truncated: rows.truncated,
        })
    }
    pub fn event_cursor(
        &self,
        project: ProjectId,
        consumer: ActorId,
        request: &Request<'_>,
    ) -> Result<i64> {
        request.check()?;
        Ok(self
            .db
            .query_row(
                "SELECT seq FROM event_cursors WHERE project=? AND consumer=?",
                params![project.to_string(), consumer.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }
    pub fn mark_events_read(
        &self,
        project: ProjectId,
        consumer: ActorId,
        seq: i64,
        request: &Request<'_>,
    ) -> Result<()> {
        if seq < 0 {
            return Err(Error::Invalid("event cursor"));
        }
        self.write(request, SILENT, |tx| {
            let highest:i64=tx.query_row("SELECT coalesce(max(seq),0) FROM events WHERE project=?",[project.to_string()],|r|r.get(0))?;
            if seq>highest { return Err(Error::Invalid("event cursor")); }
            tx.execute("INSERT INTO event_cursors (project, consumer, seq) VALUES(?,?,?) ON CONFLICT(project,consumer) DO UPDATE SET seq=max(seq,excluded.seq)",params![project.to_string(),consumer.to_string(),seq])?;
            Ok(())
        })
    }
}
