//! Feeding an external channel into a component: [`Handoff`] carries the
//! receiver through props, [`Hooks::use_receiver`] drains it.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{broadcast, mpsc, watch};

use crate::hooks::Hooks;

/// A value that travels through props and can be taken out exactly once.
///
/// Props must be `Clone + PartialEq + Default`, and a channel receiver is
/// none of those. `Handoff` wraps one (or any other single-owner value) so it
/// can sit in a props struct: clones share one slot, equality is identity of
/// that slot (so passing the same handle down never re-renders the child),
/// and [`Default`] is an empty slot. Create it where the channel is created
/// and give a clone to whoever mounts the component.
///
/// ```
/// use ntui::Handoff;
///
/// let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
/// let handoff = Handoff::new(rx);
/// let shared = handoff.clone();
/// assert_eq!(handoff, shared);
/// assert!(shared.take().is_some()); // first taker gets it
/// assert!(handoff.take().is_none()); // everyone else gets nothing
/// # drop(tx);
/// ```
///
/// Because the receiver is single-owner, a component that unmounts and
/// mounts again finds the slot empty. See [`Hooks::use_receiver`].
pub struct Handoff<T>(Arc<Mutex<Option<T>>>);

impl<T> Handoff<T> {
    /// Wraps `value` in a fresh, full slot.
    pub fn new(value: T) -> Self {
        Handoff(Arc::new(Mutex::new(Some(value))))
    }

    /// Removes and returns the value, or `None` if it was already taken
    /// (through this handle or any clone) or the handle came from
    /// [`Default`].
    pub fn take(&self) -> Option<T> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl<T> Clone for Handoff<T> {
    fn clone(&self) -> Self {
        Handoff(self.0.clone())
    }
}

impl<T> PartialEq for Handoff<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for Handoff<T> {}

/// An empty slot. Two defaults are distinct (the same caveat as
/// [`Shared`](crate::Shared)), so always pass an explicit handle.
impl<T> Default for Handoff<T> {
    fn default() -> Self {
        Handoff(Arc::new(Mutex::new(None)))
    }
}

impl<T> std::fmt::Debug for Handoff<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let full = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        f.write_str(if full {
            "Handoff(full)"
        } else {
            "Handoff(empty)"
        })
    }
}

/// A tokio channel receiver that [`Hooks::use_receiver`] can drain.
///
/// Implemented for `mpsc::Receiver`, `mpsc::UnboundedReceiver`,
/// `broadcast::Receiver` (a lagging receiver skips the missed messages and
/// keeps going) and `watch::Receiver` (yields the new value on every change;
/// the value present at subscription is not replayed).
pub trait ChannelReceiver {
    /// What the channel carries.
    type Item;

    /// Waits for the next item. `None` means the channel is closed.
    fn next_item(&mut self) -> impl Future<Output = Option<Self::Item>> + Send;
}

impl<T: Send> ChannelReceiver for mpsc::Receiver<T> {
    type Item = T;
    fn next_item(&mut self) -> impl Future<Output = Option<T>> + Send {
        self.recv()
    }
}

impl<T: Send> ChannelReceiver for mpsc::UnboundedReceiver<T> {
    type Item = T;
    fn next_item(&mut self) -> impl Future<Output = Option<T>> + Send {
        self.recv()
    }
}

impl<T: Clone + Send> ChannelReceiver for broadcast::Receiver<T> {
    type Item = T;
    async fn next_item(&mut self) -> Option<T> {
        loop {
            match self.recv().await {
                Ok(item) => return Some(item),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl<T: Clone + Send + Sync> ChannelReceiver for watch::Receiver<T> {
    type Item = T;
    async fn next_item(&mut self) -> Option<T> {
        self.changed().await.ok()?;
        let value = self.borrow_and_update().clone();
        Some(value)
    }
}

impl<'a> Hooks<'a> {
    /// Drains a tokio channel into the component: spawns a task on mount
    /// (like [`Hooks::use_future`]) that takes the receiver out of `rx` and
    /// calls `on_item` for each message until the channel closes or the
    /// component unmounts. `on_item` runs on the task, so capture
    /// [`State`](crate::State) handles, not references.
    ///
    /// Pass the receiver in through props as a [`Handoff`]; see it for why.
    /// The receiver can only be taken once. If it is already gone when the
    /// task starts (the component was unmounted and mounted again, or the
    /// handle was `Default`), the task ends immediately and nothing is
    /// delivered. To survive a remount, keep the component mounted or hand
    /// it a fresh channel.
    ///
    /// ```
    /// use ntui::{component, element, Handoff, Hooks, Element};
    /// use tokio::sync::mpsc::UnboundedReceiver;
    ///
    /// #[derive(Clone, PartialEq, Default)]
    /// struct LogProps { rx: Handoff<UnboundedReceiver<String>> }
    ///
    /// #[component]
    /// fn Log(props: &LogProps, hooks: &mut Hooks) -> Element {
    ///     let lines = hooks.use_state(Vec::<String>::new);
    ///     let sink = lines.clone();
    ///     hooks.use_receiver(&props.rx, move |line| sink.update(|v| v.push(line)));
    ///     element! { Text(content: lines.get().join("\n")) }
    /// }
    /// ```
    pub fn use_receiver<R, F>(&mut self, rx: &Handoff<R>, mut on_item: F)
    where
        R: ChannelReceiver + Send + 'static,
        F: FnMut(R::Item) + Send + 'static,
    {
        let rx = rx.clone();
        self.use_future(move || async move {
            let Some(mut receiver) = rx.take() else {
                return;
            };
            while let Some(item) = receiver.next_item().await {
                on_item(item);
            }
        });
    }
}
#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::{broadcast, mpsc, watch};

    use super::Handoff;
    use crate::component::Component;
    use crate::element::Element;
    use crate::hooks::Hooks;
    use crate::props::TextProps;
    use crate::testing::TestTerminal;

    #[test]
    fn handoff_yields_its_value_exactly_once_across_clones() {
        let a = Handoff::new(7);
        let b = a.clone();
        assert_eq!(b.take(), Some(7));
        assert_eq!(a.take(), None);
    }

    #[test]
    fn handoff_compares_by_identity_not_by_content() {
        let a = Handoff::new(1);
        assert_eq!(a, a.clone());
        assert_ne!(a, Handoff::new(1));
        // `Default` is an empty handle, and two of them are distinct.
        assert_ne!(Handoff::<i32>::default(), Handoff::<i32>::default());
        assert_eq!(Handoff::<i32>::default().take(), None);
    }

    #[test]
    fn handoff_debug_does_not_require_the_payload_to_be_debug() {
        struct Opaque;
        assert_eq!(format!("{:?}", Handoff::new(Opaque)), "Handoff(full)");
        assert_eq!(
            format!("{:?}", Handoff::<Opaque>::default()),
            "Handoff(empty)"
        );
    }

    /// Sums everything arriving on a handed-in receiver and shows the total.
    struct Summer<R>(std::marker::PhantomData<R>);
    // Manual impls: #[derive] would demand R: Clone + PartialEq + Default,
    // which receivers are not. Handoff needs no such bounds.
    struct SummerProps<R> {
        rx: Handoff<R>,
    }
    impl<R> Clone for SummerProps<R> {
        fn clone(&self) -> Self {
            SummerProps {
                rx: self.rx.clone(),
            }
        }
    }
    impl<R> PartialEq for SummerProps<R> {
        fn eq(&self, other: &Self) -> bool {
            self.rx == other.rx
        }
    }
    impl<R> Default for SummerProps<R> {
        fn default() -> Self {
            SummerProps {
                rx: Handoff::default(),
            }
        }
    }
    impl<R> Component for Summer<R>
    where
        R: super::ChannelReceiver<Item = i32> + Send + 'static,
    {
        type Props = SummerProps<R>;
        fn render(props: &SummerProps<R>, hooks: &mut Hooks) -> Element {
            let total = hooks.use_state(|| 0i32);
            let t = total.clone();
            hooks.use_receiver(&props.rx, move |n| t.update(|s| *s += n));
            Element::text(TextProps {
                content: format!("total={}", total.get()),
                ..Default::default()
            })
        }
    }

    async fn settle(t: &mut TestTerminal) {
        tokio::time::sleep(Duration::from_millis(50)).await;
        t.tick().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn unbounded_mpsc_items_reach_the_component() {
        let (tx, rx) = mpsc::unbounded_channel();
        let props = SummerProps {
            rx: Handoff::new(rx),
        };
        let mut t = TestTerminal::new(
            12,
            1,
            Element::component::<Summer<mpsc::UnboundedReceiver<i32>>>(props),
        )
        .unwrap();
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=3"), "{}", t.frame_text());
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_mpsc_items_reach_the_component() {
        let (tx, rx) = mpsc::channel(4);
        let props = SummerProps {
            rx: Handoff::new(rx),
        };
        let mut t = TestTerminal::new(
            12,
            1,
            Element::component::<Summer<mpsc::Receiver<i32>>>(props),
        )
        .unwrap();
        tx.send(5).await.unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=5"));
    }

    #[tokio::test(start_paused = true)]
    async fn broadcast_items_reach_the_component_and_lag_is_skipped() {
        let (tx, rx) = broadcast::channel(2);
        let props = SummerProps {
            rx: Handoff::new(rx),
        };
        let mut t = TestTerminal::new(
            12,
            1,
            Element::component::<Summer<broadcast::Receiver<i32>>>(props),
        )
        .unwrap();
        // Capacity 2: the first send is overwritten before the task runs, so
        // the receiver observes `Lagged`, which must not end the stream.
        for n in [100, 1, 2] {
            tx.send(n).unwrap();
        }
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=3"), "{}", t.frame_text());
        tx.send(10).unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=13"), "{}", t.frame_text());
    }

    #[tokio::test(start_paused = true)]
    async fn watch_delivers_each_change() {
        let (tx, rx) = watch::channel(0);
        let props = SummerProps {
            rx: Handoff::new(rx),
        };
        let mut t = TestTerminal::new(
            12,
            1,
            Element::component::<Summer<watch::Receiver<i32>>>(props),
        )
        .unwrap();
        tx.send(4).unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=4"), "{}", t.frame_text());
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_mount_with_the_taken_handle_receives_nothing() {
        let (tx, rx) = mpsc::unbounded_channel();
        let handoff = Handoff::new(rx);
        assert!(handoff.take().is_some());
        let props = SummerProps { rx: handoff };
        let mut t = TestTerminal::new(
            12,
            1,
            Element::component::<Summer<mpsc::UnboundedReceiver<i32>>>(props),
        )
        .unwrap();
        let _ = tx.send(1);
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=0"));
    }
}
