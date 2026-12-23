use crate::config::Session;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

pub(crate) async fn load(path: &Path) -> io::Result<HashMap<String, Session>> {
    let contents = match tokio::fs::read(path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };

    let mut sessions: HashMap<String, Session> = serde_json::from_slice(&contents)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    for session in sessions.values_mut() {
        if session.in_flight {
            session.in_flight = false;
            session.paused = true;
        }
    }
    Ok(sessions)
}

pub(crate) async fn save(path: &Path, sessions: &HashMap<String, Session>) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent).await?;

    let file_name = path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("state.json"))
        .to_string_lossy();
    let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{sequence}.tmp",
        std::process::id()
    ));
    let contents = serde_json::to_vec(sessions)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    tokio::fs::write(&temp_path, contents).await?;
    if let Err(error) = tokio::fs::rename(&temp_path, path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(error);
    }

    Ok(())
}

pub(crate) fn should_renew(session: &Session, now: DateTime<Utc>) -> bool {
    !session.paused && !session.in_flight && session.duration > 0 && session.next_check <= now
}

#[cfg(test)]
mod tests {
    use super::{load, save, should_renew};
    use crate::config::Session;
    use chrono::Utc;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_state_path() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("autopbf-state-{}-{nonce}.json", std::process::id()))
    }

    #[tokio::test]
    async fn state_round_trip_preserves_paused_sessions() {
        let path = temp_state_path();
        let sessions = HashMap::from([(
            "car-a".to_string(),
            Session {
                next_check: Utc::now(),
                duration: 45,
                paused: true,
                in_flight: false,
            },
        )]);

        save(&path, &sessions).await.unwrap();
        assert_eq!(load(&path).await.unwrap(), sessions);
        tokio::fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn missing_state_file_starts_with_no_sessions() {
        let path = temp_state_path();
        assert!(load(&path).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn interrupted_payment_is_restored_as_paused_not_in_flight() {
        let path = temp_state_path();
        let sessions = HashMap::from([(
            "car-a".to_string(),
            Session {
                next_check: Utc::now(),
                duration: 45,
                paused: false,
                in_flight: true,
            },
        )]);
        save(&path, &sessions).await.unwrap();

        let restored = load(&path).await.unwrap();
        assert!(restored["car-a"].paused);
        assert!(!restored["car-a"].in_flight);
        tokio::fs::remove_file(path).await.unwrap();
    }

    #[test]
    fn paused_session_is_never_due_for_automatic_retry() {
        let session = Session {
            next_check: Utc::now() - chrono::Duration::minutes(1),
            duration: 30,
            paused: true,
            in_flight: false,
        };
        assert!(!should_renew(&session, Utc::now()));
    }

    #[test]
    fn in_flight_session_is_not_selected_for_another_attempt() {
        let session = Session {
            next_check: Utc::now() - chrono::Duration::minutes(1),
            duration: 30,
            paused: false,
            in_flight: true,
        };
        assert!(!should_renew(&session, Utc::now()));
    }
}
