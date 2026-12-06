/// Errors that can occur while rendering or driving an ntui app.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("terminal I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A task spawned by `use_future`, `use_task`, `use_stream`,
    /// `use_receiver` or `use_interval` panicked. The app stops, the terminal
    /// is restored, and this carries the panic message.
    #[error("a hook task panicked: {0}")]
    TaskPanicked(String),
}
