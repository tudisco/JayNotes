//! The few things the backend needs from whatever app hosts it: the app-data
//! folder, managed state, events, and the AI stream channel.
//!
//! In the Tauri app (feature `tauri-app`) these are Tauri's own types,
//! re-exported, so nothing changes there. The native front ends (feature
//! `ffi`, see `ffi.rs`) have no Tauri; they get small stand-ins with the same
//! method names, so every command body compiles unchanged against either.

#[cfg(feature = "tauri-app")]
pub use tauri::{ipc::Channel, AppHandle, Emitter, Manager, State};

/// Shows `path` selected in Finder (or the platform's file manager).
#[cfg(feature = "tauri-app")]
pub fn reveal_item_in_dir(path: &std::path::Path) -> Result<(), String> {
    tauri_plugin_opener::reveal_item_in_dir(path).map_err(|e| e.to_string())
}

#[cfg(not(feature = "tauri-app"))]
pub use native::*;

#[cfg(not(feature = "tauri-app"))]
mod native {
    use serde::Serialize;
    use std::any::{Any, TypeId};
    use std::collections::HashMap;
    use std::marker::PhantomData;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// Receives every event the backend emits: its name and JSON payload.
    pub type EventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

    /// Stands in for `tauri::Error` where the backend formats it with `{e}`.
    #[derive(Debug)]
    pub struct HostError(String);

    impl std::fmt::Display for HostError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::error::Error for HostError {}

    struct Inner {
        data_dir: PathBuf,
        states: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
        events: EventSink,
    }

    /// The native host: cheap to clone, like Tauri's handle.
    #[derive(Clone)]
    pub struct AppHandle(Arc<Inner>);

    /// Collects managed state before the handle is shared.
    pub struct Builder {
        data_dir: PathBuf,
        states: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
        events: EventSink,
    }

    impl Builder {
        pub fn new(data_dir: PathBuf, events: EventSink) -> Self {
            Builder { data_dir, states: HashMap::new(), events }
        }

        pub fn manage<T: Send + Sync + 'static>(mut self, value: T) -> Self {
            self.states.insert(TypeId::of::<T>(), Box::new(value));
            self
        }

        pub fn build(self) -> AppHandle {
            AppHandle(Arc::new(Inner { data_dir: self.data_dir, states: self.states, events: self.events }))
        }
    }

    pub struct PathResolver<'a>(&'a Inner);

    impl PathResolver<'_> {
        pub fn app_data_dir(&self) -> Result<PathBuf, HostError> {
            Ok(self.0.data_dir.clone())
        }

        /// The same folder, as Tauri gives on macOS: settings sit beside
        /// the indexes and chat history.
        pub fn app_config_dir(&self) -> Result<PathBuf, HostError> {
            Ok(self.0.data_dir.clone())
        }
    }

    /// Borrowed managed state, like `tauri::State`.
    pub struct State<'r, T: Send + Sync + 'static>(&'r T);

    impl<'r, T: Send + Sync + 'static> State<'r, T> {
        pub fn inner(&self) -> &'r T {
            self.0
        }
    }

    impl<T: Send + Sync + 'static> std::ops::Deref for State<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            self.0
        }
    }

    /// `app.state::<T>()` and `app.path()`, as in `tauri::Manager`.
    pub trait Manager {
        fn state<T: Send + Sync + 'static>(&self) -> State<'_, T>;
        fn path(&self) -> PathResolver<'_>;
    }

    impl Manager for AppHandle {
        fn state<T: Send + Sync + 'static>(&self) -> State<'_, T> {
            let any = self.0.states.get(&TypeId::of::<T>()).unwrap_or_else(|| {
                panic!("state not managed: {}", std::any::type_name::<T>())
            });
            State(any.downcast_ref::<T>().expect("managed state has the type it was stored under"))
        }

        fn path(&self) -> PathResolver<'_> {
            PathResolver(&self.0)
        }
    }

    /// `app.emit(event, payload)`, as in `tauri::Emitter`.
    pub trait Emitter {
        fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) -> Result<(), HostError>;
    }

    impl Emitter for AppHandle {
        fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) -> Result<(), HostError> {
            let value = serde_json::to_value(payload).map_err(|e| HostError(e.to_string()))?;
            (self.0.events)(event, value);
            Ok(())
        }
    }

    /// The AI chat's event stream, like `tauri::ipc::Channel`: each message is
    /// serialized and handed to the front end's callback.
    pub struct Channel<T> {
        sink: Arc<dyn Fn(serde_json::Value) + Send + Sync>,
        _type: PhantomData<fn(T)>,
    }

    impl<T> Clone for Channel<T> {
        fn clone(&self) -> Self {
            Channel { sink: self.sink.clone(), _type: PhantomData }
        }
    }

    impl<T: Serialize> Channel<T> {
        pub fn new(sink: impl Fn(serde_json::Value) + Send + Sync + 'static) -> Self {
            Channel { sink: Arc::new(sink), _type: PhantomData }
        }

        pub fn send(&self, data: T) -> Result<(), HostError> {
            let value = serde_json::to_value(data).map_err(|e| HostError(e.to_string()))?;
            (self.sink)(value);
            Ok(())
        }
    }

    pub fn reveal_item_in_dir(path: &Path) -> Result<(), String> {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .status()
            .map_err(|e| e.to_string())
            .and_then(|s| if s.success() { Ok(()) } else { Err(format!("open -R exited with {s}")) })
    }
}
