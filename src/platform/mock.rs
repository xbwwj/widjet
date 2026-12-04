//! A headless platform backend.
//!
//! The mock records every native operation and replays scripted events, so the
//! script thread can be exercised without a compositor. It is the backend the
//! test suite runs against.

use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use crate::{
    canvas::{Snapshot, WidgetId, WidgetSpec},
    platform::{PlatformError, PlatformEvent, PlatformEventSource, PlatformHost, PopupRequest},
};

#[derive(Default)]
struct MockState {
    events: VecDeque<PlatformEvent>,
    created: Vec<(WidgetId, WidgetSpec)>,
    updated: Vec<(WidgetId, WidgetSpec)>,
    destroyed: Vec<WidgetId>,
    presented: Vec<(WidgetId, Snapshot)>,
    popups: Vec<(WidgetId, PopupRequest)>,
}

/// A platform backend that records what the script thread asks for.
pub struct MockPlatform {
    state: Arc<Mutex<MockState>>,
    signal: Arc<Condvar>,
    configured: Arc<Mutex<HashSet<WidgetId>>>,
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl MockPlatform {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState::default())),
            signal: Arc::new(Condvar::new()),
            configured: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// A handle that can drive the backend from another thread.
    pub fn handle(&self) -> MockHandle {
        MockHandle {
            state: self.state.clone(),
            signal: self.signal.clone(),
        }
    }

    /// Mark a widget as configured, so it can receive frame callbacks.
    pub fn configure(&self, widget_id: WidgetId) {
        self.configured.lock().unwrap().insert(widget_id);
    }
}

/// A thread safe view on a mock backend.
#[derive(Clone)]
pub struct MockHandle {
    state: Arc<Mutex<MockState>>,
    signal: Arc<Condvar>,
}

impl MockHandle {
    /// Queue a native event.
    pub fn push_event(&self, event: PlatformEvent) {
        self.state.lock().unwrap().events.push_back(event);
        self.signal.notify_all();
    }

    /// The widgets the script thread created.
    pub fn created(&self) -> Vec<WidgetId> {
        self.state
            .lock()
            .unwrap()
            .created
            .iter()
            .map(|(widget_id, _)| *widget_id)
            .collect()
    }

    /// The widgets the script thread destroyed.
    pub fn destroyed(&self) -> Vec<WidgetId> {
        self.state.lock().unwrap().destroyed.clone()
    }

    /// The snapshots the script thread presented, in order.
    pub fn presented(&self) -> Vec<(WidgetId, Snapshot)> {
        self.state.lock().unwrap().presented.clone()
    }

    /// The popups the script thread requested.
    pub fn popups(&self) -> Vec<(WidgetId, PopupRequest)> {
        self.state.lock().unwrap().popups.clone()
    }
}

impl PlatformEventSource for MockPlatform {
    fn dispatch(&mut self, timeout: Option<Duration>) -> Result<Vec<PlatformEvent>, PlatformError> {
        let mut state = self.state.lock().unwrap();
        if state.events.is_empty() {
            // Wait like a real backend would: until an event arrives or the
            // timeout expires.
            let wait = timeout.unwrap_or(Duration::from_millis(50));
            let (guard, _) = self.signal.wait_timeout(state, wait).unwrap();
            state = guard;
        }
        Ok(state.events.drain(..).collect())
    }
}

impl PlatformHost for MockPlatform {
    fn create_widget(&mut self, widget_id: WidgetId, spec: &WidgetSpec) {
        self.state.lock().unwrap().created.push((widget_id, *spec));
    }

    fn update_widget(&mut self, widget_id: WidgetId, spec: &WidgetSpec) {
        self.state.lock().unwrap().updated.push((widget_id, *spec));
    }

    fn destroy_widget(&mut self, widget_id: WidgetId) {
        self.state.lock().unwrap().destroyed.push(widget_id);
    }

    fn present(&mut self, widget_id: WidgetId, snapshot: &Snapshot, _wants_frame: bool) -> bool {
        self.state
            .lock()
            .unwrap()
            .presented
            .push((widget_id, snapshot.clone()));
        true
    }

    fn is_widget_configured(&self, widget_id: WidgetId) -> bool {
        self.configured.lock().unwrap().contains(&widget_id)
    }

    fn has_pending_frame_callback(&self, _widget_id: WidgetId) -> bool {
        false
    }

    fn request_frame_callback(&mut self, _widget_id: WidgetId) {}

    fn reset_frame_callback(&mut self, _widget_id: WidgetId) {}

    fn show_popup(
        &mut self,
        widget_id: WidgetId,
        request: &PopupRequest,
    ) -> Result<(), PlatformError> {
        self.state.lock().unwrap().popups.push((widget_id, request.clone()));
        Ok(())
    }

    fn close_popup(&mut self, _widget_id: WidgetId) {}
}
