use anyhow::{Result, ensure};
use serde::Serialize;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Serialize, Default)]
pub struct Event {
    stage: &'static str,
    detail: String,
    done: u64,
    total: u64,
    unit: &'static str,
    cancelable: bool,
}

struct State {
    event: Event,
    cancelled: bool,
    last: Instant,
}

#[derive(Clone)]
pub struct Progress {
    state: Arc<Mutex<State>>,
    emit: Arc<dyn Fn(Event) + Send + Sync>,
}

impl Default for Progress {
    fn default() -> Self {
        Self::new(|_| {})
    }
}

impl Progress {
    pub fn new(f: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                event: Event {
                    cancelable: true,
                    ..Event::default()
                },
                cancelled: false,
                last: Instant::now(),
            })),
            emit: Arc::new(f),
        }
    }
    pub fn cancel(&self) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        ensure!(s.event.cancelable, "正在提交或恢复，请等待完成");
        s.cancelled = true;
        Ok(())
    }
    pub fn check(&self) -> Result<()> {
        ensure!(!self.state.lock().unwrap().cancelled, "操作已取消");
        Ok(())
    }
    /// Cancellation and entering the irreversible portion share one mutex.
    pub fn seal(&self) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        ensure!(!s.cancelled, "操作已取消");
        s.event.cancelable = false;
        Ok(())
    }
    pub fn begin(
        &self,
        stage: &'static str,
        detail: impl Into<String>,
        total: u64,
        unit: &'static str,
    ) {
        let mut s = self.state.lock().unwrap();
        s.event = Event {
            stage,
            detail: detail.into(),
            total,
            unit,
            done: 0,
            cancelable: s.event.cancelable,
        };
        s.last = Instant::now();
        (self.emit)(s.event.clone());
    }
    pub fn detail(&self, detail: &str) {
        self.state.lock().unwrap().event.detail = detail.to_owned();
    }
    pub fn advance(&self, n: u64) {
        let mut s = self.state.lock().unwrap();
        s.event.done = s.event.done.saturating_add(n);
        if s.last.elapsed() >= Duration::from_millis(100) || s.event.done == s.event.total {
            s.last = Instant::now();
            (self.emit)(s.event.clone());
        }
    }
}
