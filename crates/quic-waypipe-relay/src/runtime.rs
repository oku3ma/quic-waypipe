use std::path::PathBuf;

pub struct SocketCleanup(pub PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub async fn next_telemetry_tick(interval: &mut tokio::time::Interval, enabled: bool) {
    if enabled {
        interval.tick().await;
    } else {
        std::future::pending::<()>().await;
    }
}
