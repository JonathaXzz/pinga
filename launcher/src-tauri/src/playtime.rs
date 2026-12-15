//! Pinga 1.4.5: o tempo de jogo (as horas jogadas e a última sessão) e as configurações gráficas
//! que o jogador guardou para voltar a elas depois de um preset, ao lado de `launcher-config.json`.
//!
//! O tempo de cada partida é o do processo do jogo (do Play até ele fechar). Sem o arquivo ainda
//! (a primeira vez com esta versão), o total começa dos logs de sessão já guardados
//! (`logs/sessoes/*-jogo.log`: do arquivo criado à última escrita), para não começar do zero.

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const STATS: &str = "tempo-de-jogo.json";
const SAVED: &str = "minhas-configs.json";
/// Uma partida mais curta que isto (o jogo fechou na abertura) não conta.
const LEAST_SECS: u64 = 30;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Stats {
    /// Segundos jogados ao todo.
    pub total_secs: u64,
    /// Partidas contadas.
    pub sessions: u32,
    /// Quanto durou a última partida, em segundos.
    pub last_secs: u64,
    /// Quando a última partida terminou (segundos desde 1970, UTC).
    pub last_end: u64,
    /// Desde quando o tempo é contado (segundos desde 1970, UTC).
    pub since: u64,
}

fn unix(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Stats {
    fn add(&mut self, start: u64, length: u64, end: u64) {
        if length < LEAST_SECS {
            return;
        }
        self.total_secs += length;
        self.sessions += 1;
        self.last_secs = length;
        self.last_end = end;
        if self.since == 0 || start < self.since {
            self.since = start;
        }
    }
}

/// As partidas dos logs de sessão guardados, da mais antiga à mais nova.
fn from_logs(base: &Path) -> Stats {
    let mut stats = Stats::default();
    let Ok(entries) = fs::read_dir(base.join("logs").join("sessoes")) else {
        return stats;
    };
    let mut runs: Vec<(u64, u64)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with("-jogo.log"))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((unix(meta.created().ok()?), unix(meta.modified().ok()?)))
        })
        .collect();
    runs.sort_unstable();
    for (start, end) in runs {
        stats.add(start, end.saturating_sub(start), end);
    }
    stats
}

fn read<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?).with_context(|| format!("Gravando {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("Gravando {}", path.display()))
}

/// O tempo de jogo como está agora.
pub fn load(base: &Path) -> Stats {
    read(&base.join(STATS)).unwrap_or_else(|| from_logs(base))
}

/// Conta uma partida que acabou de terminar, depois de `played`.
pub fn record(base: &Path, played: Duration) {
    let path = base.join(STATS);
    let stats = match read::<Stats>(&path) {
        Some(mut stats) => {
            let end = unix(SystemTime::now());
            stats.add(end.saturating_sub(played.as_secs()), played.as_secs(), end);
            stats
        }
        // A primeira vez: o log desta partida já está entre os da pasta.
        None => from_logs(base),
    };
    if let Err(error) = write(&path, &stats) {
        eprintln!("tempo de jogo: {error:#}");
    }
}

/// As configurações que o jogador guardou: as opções do F10 (`settings.ini`) e o perfil do console.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Saved {
    pub values: BTreeMap<String, String>,
    pub console: String,
    /// Quando foram guardadas (segundos desde 1970, UTC).
    pub saved_at: u64,
}

pub fn saved(base: &Path) -> Option<Saved> {
    read(&base.join(SAVED))
}

pub fn save(base: &Path, mut saved: Saved) -> Result<Saved> {
    saved.saved_at = unix(SystemTime::now());
    write(&base.join(SAVED), &saved)?;
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_shorter_than_half_a_minute_does_not_count() {
        let mut s = Stats::default();
        s.add(100, 10, 110);
        assert_eq!(s, Stats::default());
        s.add(100, 3600, 3700);
        s.add(5000, 600, 5600);
        assert_eq!((s.total_secs, s.sessions, s.last_secs, s.last_end, s.since), (4200, 2, 600, 5600, 100));
    }

    #[test]
    fn the_first_record_takes_the_logs_and_later_ones_add() {
        let base = std::env::temp_dir().join(format!("pinga-playtime-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("logs").join("sessoes")).unwrap();
        assert_eq!(load(&base), Stats::default());
        record(&base, Duration::from_secs(5));
        assert_eq!(load(&base).sessions, 0);
        record(&base, Duration::from_secs(120));
        let s = load(&base);
        assert_eq!((s.sessions, s.total_secs, s.last_secs), (1, 120, 120));
        let kept = save(&base, Saved { values: [("frame_rate".into(), "60".into())].into(), console: "series-s".into(), saved_at: 0 }).unwrap();
        assert!(kept.saved_at > 0);
        assert_eq!(saved(&base), Some(kept));
        let _ = fs::remove_dir_all(&base);
    }
}
