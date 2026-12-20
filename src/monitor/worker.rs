use crate::monitor::collector::{
    CpuCollector, DetailsCollector, DiskCollector, GpuCollector, NetworkCollector,
};
use crate::monitor::metrics::{MetricsSnapshot, WaveformBuffer};
use arc_swap::ArcSwap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct MetricsWorker {
    shared_snapshot: Arc<ArcSwap<MetricsSnapshot>>,
    is_running: Arc<AtomicBool>,
    resume_requested: Arc<AtomicBool>,
    refresh_interval_ms: Arc<AtomicU64>,
    wake_signal: Arc<(Mutex<u64>, Condvar)>,
    worker_handle: Option<JoinHandle<()>>,
}

impl MetricsWorker {
    pub fn new(interval_ms: u64) -> Self {
        let initial_snapshot = Arc::new(MetricsSnapshot::default());
        let shared = Arc::new(ArcSwap::new(initial_snapshot));
        let is_running = Arc::new(AtomicBool::new(false));
        let resume_requested = Arc::new(AtomicBool::new(false));
        let refresh_interval = Arc::new(AtomicU64::new(interval_ms.max(500)));
        let wake_signal = Arc::new((Mutex::new(0u64), Condvar::new()));

        Self {
            shared_snapshot: shared,
            is_running,
            resume_requested,
            refresh_interval_ms: refresh_interval,
            wake_signal,
            worker_handle: None,
        }
    }

    /// 获取无锁共享快照引用
    pub fn get_snapshot_handle(&self) -> Arc<ArcSwap<MetricsSnapshot>> {
        self.shared_snapshot.clone()
    }

    /// 启动采样 Worker 线程
    pub fn start(&mut self) {
        if self.is_running.swap(true, Ordering::SeqCst) {
            return;
        }

        let running_flag = self.is_running.clone();
        let resume_flag = self.resume_requested.clone();
        let interval_atomic = self.refresh_interval_ms.clone();
        let shared_snap = self.shared_snapshot.clone();
        let wake_signal = self.wake_signal.clone();

        match thread::Builder::new()
            .name("WindPath-MetricsWorker".to_string())
            .spawn(move || {
                let mut net_collector = NetworkCollector::new();
                let mut cpu_collector = CpuCollector::new();
                let mem_collector = crate::monitor::collector::memory::MemoryCollector::new();
                let mut gpu_collector = GpuCollector::new();
                let mut disk_collector = DiskCollector::new();
                let mut details_collector = DetailsCollector::new();
                let mut waveform = WaveformBuffer::new(18);

                while running_flag.load(Ordering::SeqCst) {
                    let loop_start = std::time::Instant::now();

                    // 系统休眠唤醒后立即重置网速与 CPU 采样基准，防止时间跳变爆表
                    if resume_flag.swap(false, Ordering::SeqCst) {
                        net_collector.reset_baseline();
                        cpu_collector.reset_baseline();
                    }

                    let net = net_collector.sample();
                    let cpu = cpu_collector.sample();
                    let mem = mem_collector.sample();
                    let gpu = gpu_collector.sample();
                    let disk = disk_collector.sample();

                    waveform.push(cpu.usage_percent);

                    // 详情数据（重型进程与网络枚举内部已做 3s 节流分层）
                    let details = details_collector.sample();

                    let new_snapshot = MetricsSnapshot {
                        network: net,
                        cpu,
                        memory: mem,
                        gpu,
                        disk,
                        details,
                        cpu_waveform: waveform.clone(),
                    };

                    shared_snap.store(Arc::new(new_snapshot));

                    // 扣除本轮采集实际执行开销，使用 Condvar 一次性等待，
                    // 休眠期间零多余 CPU 唤醒，同时保证 stop/resume 瞬时响应。
                    let base_sleep_ms = interval_atomic.load(Ordering::SeqCst);
                    let elapsed_ms = loop_start.elapsed().as_millis() as u64;
                    let sleep_ms = base_sleep_ms.saturating_sub(elapsed_ms);

                    if sleep_ms > 0 && running_flag.load(Ordering::SeqCst) {
                        let (lock, cvar) = &*wake_signal;
                        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let seq_before = *guard;
                        let _ = cvar.wait_timeout_while(
                            guard,
                            Duration::from_millis(sleep_ms),
                            |seq| *seq == seq_before && running_flag.load(Ordering::SeqCst),
                        );
                    }
                }

                // 线程退出时释放所有局部 collector 句柄（PDH、网络等）
            }) {
            Ok(handle) => {
                self.worker_handle = Some(handle);
            }
            Err(err) => {
                // 线程创建失败必须复位运行标志，允许后续重试
                self.is_running.store(false, Ordering::SeqCst);
                crate::dialog::detector::log_debug(&format!(
                    "MONITOR_WORKER_SPAWN_FAILED: 监控采样线程创建失败 ({:?})",
                    err
                ));
            }
        }
    }

    fn wake_worker(&self) {
        let (lock, cvar) = &*self.wake_signal;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cvar.notify_all();
    }

    /// 停止采样 Worker 线程并等待回收（零开销休止）
    pub fn stop(&mut self) {
        if !self.is_running.swap(false, Ordering::SeqCst) {
            return;
        }

        self.wake_worker();
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }

    /// 更新采样刷新频率
    pub fn update_interval(&self, new_interval_ms: u64) {
        self.refresh_interval_ms
            .store(new_interval_ms.max(500), Ordering::SeqCst);
        self.wake_worker();
    }

    /// 休眠唤醒后重置基准，防止时间跳变爆表
    pub fn notify_system_resumed(&self) {
        self.resume_requested.store(true, Ordering::SeqCst);
        self.wake_worker();
    }
}

impl Drop for MetricsWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_worker_starts_resumes_and_stops_promptly() {
        // 使用较长采样周期（10 秒），等待首轮采样进入 Condvar 等待后再停止，
        // 精准验证 Condvar 唤醒退出的即时性，不受首次 PDH 计数器初始化耗时干扰。
        let mut worker = MetricsWorker::new(10_000);
        let snap_handle = worker.get_snapshot_handle();
        let initial_ptr = Arc::as_ptr(&snap_handle.load());
        worker.start();

        let wait_init = std::time::Instant::now();
        while Arc::as_ptr(&snap_handle.load()) == initial_ptr
            && wait_init.elapsed() < Duration::from_secs(5)
        {
            thread::sleep(Duration::from_millis(20));
        }

        worker.notify_system_resumed();
        let stop_started = std::time::Instant::now();
        worker.stop();
        // 即使采样间隔长达 10 秒，Condvar 唤醒后也应在 2 秒内迅速退出
        assert!(
            stop_started.elapsed() < Duration::from_secs(2),
            "Condvar 唤醒停止耗时过长: {:?}",
            stop_started.elapsed()
        );
    }
}
