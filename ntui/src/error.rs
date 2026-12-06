/// Errors that can occur while rendering or driving an ntui app.
///
/// This enum is `#[non_exhaustive]`: new variants may be added in a minor
/// release, so matches outside this crate need a wildcard arm.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("terminal I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A task spawned by `use_future`, `use_task`, `use_stream`,
    /// `use_receiver` or `use_interval` panicked. The app stops, the terminal
    /// is restored, and this carries the panic message.
    ///
    /// The panic hook has already printed this message to stderr, so a caller
    /// that prints the error is reporting the same panic a second time.
    #[error("a hook task panicked: {0}")]
    TaskPanicked(String),
}
