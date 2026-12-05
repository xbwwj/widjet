//! The script thread's task queues.
//!
//! Platform callbacks are normalized to `PlatformEvent` and then converted to
//! tasks. JavaScript is only called while `ScriptThread` executes a task.

use std::collections::VecDeque;

use crate::canvas::WidgetId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskSource {
    UserInteraction,
    Rendering,
    Timer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerKind {
    Enter,
    Leave,
    Move,
    Down,
    Up,
    Click,
    ContextMenu,
}

impl PointerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enter => "pointerenter",
            Self::Leave => "pointerleave",
            Self::Move => "pointermove",
            Self::Down => "pointerdown",
            Self::Up => "pointerup",
            Self::Click => "click",
            Self::ContextMenu => "contextmenu",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Message {
    /// The platform pointer event
    Pointer {
        widget_id: WidgetId,
        kind: PointerKind,
        x: f64,
        y: f64,
        /// The position of the pointer in the frame of the output.
        absolute_x: f64,
        absolute_y: f64,
        /// How far the pointer moved since the last pointer event.
        movement_x: f64,
        movement_y: f64,
        button: u32,
        buttons: u32,
    },
    /// The platform configure / resize event
    Configure {
        widget_id: WidgetId,
        width: u32,
        height: u32,
    },
    /// The platform close event
    Close {
        widget_id: WidgetId,
    },
    Timer,
}

#[derive(Default)]
pub struct MessageQueue {
    user_interaction: VecDeque<Message>,
    rendering: VecDeque<Message>,
    timer: VecDeque<Message>,
    timer_queued: bool,
}

impl MessageQueue {
    pub fn push(&mut self, source: TaskSource, task: Message) {
        if matches!(task, Message::Timer) {
            if self.timer_queued {
                return;
            }
            self.timer_queued = true;
        }

        match source {
            TaskSource::UserInteraction => self.user_interaction.push_back(task),
            TaskSource::Rendering => self.rendering.push_back(task),
            TaskSource::Timer => self.timer.push_back(task),
        }
    }

    /// Select one task by task-source priority.
    ///
    /// The HTML model leaves the order of the task sources to the
    /// implementation, but every browser serves user interaction before
    /// everything else. Rendering comes next so a frame is never delayed by
    /// a timer, and timers are served last.
    pub fn pop(&mut self) -> Option<Message> {
        if let Some(task) = self.user_interaction.pop_front() {
            return Some(task);
        }
        if let Some(task) = self.rendering.pop_front() {
            return Some(task);
        }
        if let Some(task) = self.timer.pop_front() {
            self.timer_queued = false;
            return Some(task);
        }
        None
    }

    pub fn is_empty(&self) -> bool {
        self.user_interaction.is_empty() && self.rendering.is_empty() && self.timer.is_empty()
    }

    /// Discard work that belongs to a surface which has been destroyed.
    /// Timer tasks are global and are intentionally left untouched.
    pub fn remove_widget_tasks(&mut self, widget_id: WidgetId) {
        fn belongs_to(task: &Message, widget_id: WidgetId) -> bool {
            match task {
                Message::Pointer { widget_id: id, .. }
                | Message::Configure { widget_id: id, .. }
                | Message::Close { widget_id: id } => *id == widget_id,
                Message::Timer => false,
            }
        }

        self.user_interaction
            .retain(|task| !belongs_to(task, widget_id));
        self.rendering.retain(|task| !belongs_to(task, widget_id));
    }

    pub fn has_timer(&self) -> bool {
        self.timer_queued
    }
}
