//! Feeding an external channel into a component: [`Handoff`] carries the
//! receiver through props, [`Hooks::use_receiver`] drains it.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{Notify, broadcast, mpsc, watch};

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
/// Because the receiver is single-owner, it is out of the slot while a
/// component is draining it. [`Hooks::use_receiver`] puts it back when the
/// component unmounts, so the next mount can take it again. If a second
/// component using the same `Handoff` mounts while the first is still
/// mounted, the second waits and starts receiving once the first unmounts.
pub struct Handoff<T>(Arc<Shared<T>>);

/// What the slot holds. `Empty` (never filled) and `Taken` (filled once, now
/// owned by a taker that is expected to give it back) differ so a waiter
/// knows whether anything will ever arrive.
enum Slot<T> {
    Empty,
    Full(T),
    Taken,
}

struct Shared<T> {
    slot: Mutex<Slot<T>>,
    /// Signalled by `put_back`. `notify_one` stores a permit when nobody is
    /// waiting, so a put-back between a waiter's state check and its await is
    /// not lost.
    returned: Notify,
}

impl<T> Shared<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, Slot<T>> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T> Handoff<T> {
    /// Wraps `value` in a fresh, full slot.
    pub fn new(value: T) -> Self {
        Self::with_slot(Slot::Full(value))
    }

    fn with_slot(slot: Slot<T>) -> Self {
        Handoff(Arc::new(Shared {
            slot: Mutex::new(slot),
            returned: Notify::new(),
        }))
    }

    /// Removes and returns the value, or `None` if it was already taken
    /// (through this handle or any clone) or the handle came from
    /// [`Default`].
    pub fn take(&self) -> Option<T> {
        let mut slot = self.0.lock();
        match std::mem::replace(&mut *slot, Slot::Taken) {
            Slot::Full(value) => Some(value),
            // Nothing to take: leave the state as it was.
            previous @ (Slot::Empty | Slot::Taken) => {
                *slot = previous;
                None
            }
        }
    }

    /// Returns a value to the shared slot so the next [`take`](Self::take)
    /// finds it, and wakes one task waiting in [`acquire`](Self::acquire).
    /// Replaces whatever is there.
    pub(crate) fn put_back(&self, value: T) {
        *self.0.lock() = Slot::Full(value);
        self.0.returned.notify_one();
    }

    /// Takes the value, waiting while another taker holds it. Returns `None`
    /// only for a slot that was never filled. Dropping the future while it
    /// waits is safe: tokio hands a consumed notification on to the next
    /// waiter.
    async fn acquire(&self) -> Option<T> {
        loop {
            // Create the waiter before looking at the state. A `put_back`
            // after the check but before the await is then still observed
            // (and `notify_one` keeps a permit even with no waiter).
            let notified = self.0.returned.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut slot = self.0.lock();
                match std::mem::replace(&mut *slot, Slot::Taken) {
                    Slot::Full(value) => return Some(value),
                    Slot::Empty => {
                        *slot = Slot::Empty;
                        return None;
                    }
                    Slot::Taken => {}
                }
            }
            notified.await;
        }
    }
}

/// Owns a taken value and restores it to its [`Handoff`] on drop. Dropping
/// covers every way the owning task can end: it returns, it panics (the
/// unwind drops the guard), or it is aborted (tokio drops the future without
/// polling it again). Dereferences to the value.
struct Restore<T> {
    slot: Handoff<T>,
    value: Option<T>,
}

impl<T> std::ops::Deref for Restore<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value.as_ref().expect("value is present until drop")
    }
}

impl<T> std::ops::DerefMut for Restore<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_mut().expect("value is present until drop")
    }
}

impl<T> Drop for Restore<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            self.slot.put_back(value);
        }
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
        Handoff::with_slot(Slot::Empty)
    }
}

impl<T> std::fmt::Debug for Handoff<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let full = matches!(*self.0.lock(), Slot::Full(_));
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
/// keeps going) and `watch::Receiver` (yields the current value first, then
/// each change).
pub trait ChannelReceiver {
    /// What the channel carries.
    type Item;

    /// An item to deliver as soon as the component mounts, before waiting on
    /// [`next_item`](Self::next_item). Called once per mount. The default is
    /// `None`; `watch::Receiver` uses it to deliver the value it holds.
    fn initial_item(&mut self) -> Option<Self::Item> {
        None
    }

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
    fn initial_item(&mut self) -> Option<T> {
        Some(self.borrow_and_update().clone())
    }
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
    /// The task takes the receiver out of the `Handoff` and owns it while it
    /// runs. When the task ends for any reason (unmount, panic, or the
    /// channel closing) the receiver goes back into the `Handoff`, so a
    /// component that unmounts and mounts again keeps receiving from the same
    /// channel and senders never see it closed. What arrives in between
    /// depends on the channel: an `mpsc` buffers values sent while unmounted
    /// and delivers them on remount, a `broadcast` receiver delivers what it
    /// still retains, and a `watch` delivers the current value on mount. A
    /// closed receiver is also put back; the next mount then ends
    /// immediately.
    ///
    /// This holds when the remount happens in the same render as the unmount
    /// (for example a changed key): the new task waits until the old task has
    /// been dropped and returned the receiver, then takes it.
    ///
    /// Only one mounted component can drain a `Handoff` at a time. If a
    /// second component using the same `Handoff` mounts while the first is
    /// still mounted, the second waits and receives nothing until the first
    /// unmounts, then takes over. A `Default` (never filled) `Handoff`
    /// delivers nothing: the task ends at once.
    ///
    /// The `Handoff` is read when the component mounts. Passing a different
    /// one to an already-mounted instance is ignored, as with
    /// [`Hooks::use_future`]; give the component a new key to remount it with
    /// the new `Handoff`.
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
            let Some(receiver) = rx.acquire().await else {
                return;
            };
            let mut owned = Restore {
                slot: rx,
                value: Some(receiver),
            };
            if let Some(item) = owned.initial_item() {
                on_item(item);
            }
            while let Some(item) = owned.next_item().await {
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
    async fn watch_delivers_the_current_value_on_mount() {
        let (_tx, rx) = watch::channel(7);
        let props = SummerProps {
            rx: Handoff::new(rx),
        };
        let mut t = TestTerminal::new(
            12,
            1,
            Element::component::<Summer<watch::Receiver<i32>>>(props),
        )
        .unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=7"), "{}", t.frame_text());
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

    /// Shows `Summer` only while `show` is true, so a test can unmount and
    /// remount it by flipping state from outside.
    struct Gate<R>(std::marker::PhantomData<R>);
    struct GateProps<R> {
        rx: Handoff<R>,
        show: crate::test_util::Shared<Option<crate::State<bool>>>,
    }
    impl<R> Clone for GateProps<R> {
        fn clone(&self) -> Self {
            GateProps {
                rx: self.rx.clone(),
                show: self.show.clone(),
            }
        }
    }
    impl<R> PartialEq for GateProps<R> {
        fn eq(&self, other: &Self) -> bool {
            self.rx == other.rx && self.show == other.show
        }
    }
    impl<R> Default for GateProps<R> {
        fn default() -> Self {
            GateProps {
                rx: Handoff::default(),
                show: Default::default(),
            }
        }
    }
    impl<R> Component for Gate<R>
    where
        R: super::ChannelReceiver<Item = i32> + Send + 'static,
    {
        type Props = GateProps<R>;
        fn render(props: &GateProps<R>, hooks: &mut Hooks) -> Element {
            let show = hooks.use_state(|| true);
            *props.show.lock() = Some(show.clone());
            if show.get() {
                Element::fragment(vec![Element::component::<Summer<R>>(SummerProps {
                    rx: props.rx.clone(),
                })])
            } else {
                Element::fragment(vec![])
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_remounted_component_keeps_receiving_from_the_same_channel() {
        let (tx, rx) = mpsc::unbounded_channel();
        let props = GateProps {
            rx: Handoff::new(rx),
            show: Default::default(),
        };
        let mut t = TestTerminal::new(
            12,
            1,
            Element::component::<Gate<mpsc::UnboundedReceiver<i32>>>(props.clone()),
        )
        .unwrap();
        let show = props.show.lock().clone().unwrap();

        tx.send(1).unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=1"), "{}", t.frame_text());

        show.set(false);
        settle(&mut t).await;
        assert!(!t.frame_text().contains("total="), "{}", t.frame_text());

        // Unmounted: the receiver went back into the Handoff, so the sender
        // still works. An mpsc buffers, so these are delivered on remount
        // (a broadcast or watch would instead only show what is current).
        tx.send(10).expect("sender must survive the unmount");
        settle(&mut t).await;

        show.set(true);
        settle(&mut t).await; // renders and spawns the new task
        settle(&mut t).await; // lets the task drain and the state show
        assert!(
            t.frame_text().contains("total=10"),
            "values sent while unmounted are buffered and delivered: {}",
            t.frame_text()
        );

        tx.send(5).unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=15"), "{}", t.frame_text());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_sender_keeps_the_last_state_and_the_app_running() {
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
        tx.send(3).unwrap();
        drop(tx);
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=3"), "{}", t.frame_text());
        settle(&mut t).await; // a second pass must not error or exit either
        assert!(t.frame_text().contains("total=3"), "{}", t.frame_text());
        assert!(!t.exited());
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_handoff_delivers_nothing_and_does_not_panic() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let props = SummerProps {
            rx: Handoff::<mpsc::UnboundedReceiver<i32>>::default(),
        };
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

    /// Renders `Summer` under a key taken from state, so changing the key
    /// unmounts and mounts it within a single render.
    struct KeyGate;
    #[derive(Clone, PartialEq, Default)]
    struct KeyGateProps {
        rx: Handoff<mpsc::UnboundedReceiver<i32>>,
        key: crate::test_util::Shared<Option<crate::State<u32>>>,
    }
    impl Component for KeyGate {
        type Props = KeyGateProps;
        fn render(props: &KeyGateProps, hooks: &mut Hooks) -> Element {
            let key = hooks.use_state(|| 0u32);
            *props.key.lock() = Some(key.clone());
            Element::fragment(vec![
                Element::component::<Summer<mpsc::UnboundedReceiver<i32>>>(SummerProps {
                    rx: props.rx.clone(),
                })
                .with_key(format!("k{}", key.get())),
            ])
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_same_frame_remount_by_key_change_keeps_receiving() {
        let (tx, rx) = mpsc::unbounded_channel();
        let props = KeyGateProps {
            rx: Handoff::new(rx),
            key: Default::default(),
        };
        let mut t = TestTerminal::new(12, 1, Element::component::<KeyGate>(props.clone())).unwrap();
        let key = props.key.lock().clone().unwrap();

        tx.send(1).unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=1"), "{}", t.frame_text());

        // k0 unmounts and k1 mounts in the same commit; the aborted task has
        // not been dropped yet when the new task starts.
        key.set(1);
        t.tick().await.unwrap(); // renders: unmount k0, mount k1
        tx.send(10).unwrap();
        settle(&mut t).await;
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=10"), "{}", t.frame_text());

        tx.send(5).unwrap();
        settle(&mut t).await;
        assert!(t.frame_text().contains("total=15"), "{}", t.frame_text());
    }

    /// Two `Summer`s sharing one Handoff; the first can be hidden.
    struct Pair;
    #[derive(Clone, PartialEq, Default)]
    struct PairProps {
        rx: Handoff<mpsc::UnboundedReceiver<i32>>,
        show_first: crate::test_util::Shared<Option<crate::State<bool>>>,
    }
    impl Component for Pair {
        type Props = PairProps;
        fn render(props: &PairProps, hooks: &mut Hooks) -> Element {
            let first = hooks.use_state(|| true);
            *props.show_first.lock() = Some(first.clone());
            let summer = |key: &str| {
                Element::component::<Summer<mpsc::UnboundedReceiver<i32>>>(SummerProps {
                    rx: props.rx.clone(),
                })
                .with_key(key)
            };
            let mut children = Vec::new();
            if first.get() {
                children.push(summer("first"));
            }
            children.push(summer("second"));
            Element::fragment(children)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_live_consumers_do_not_both_receive_and_the_second_waits() {
        let (tx, rx) = mpsc::unbounded_channel();
        let props = PairProps {
            rx: Handoff::new(rx),
            show_first: Default::default(),
        };
        let mut t = TestTerminal::new(30, 1, Element::component::<Pair>(props.clone())).unwrap();
        let first = props.show_first.lock().clone().unwrap();

        tx.send(1).unwrap();
        tx.send(2).unwrap();
        settle(&mut t).await;
        settle(&mut t).await;
        let frame = t.frame_text();
        assert_eq!(frame.matches("total=3").count(), 1, "{frame}");
        assert_eq!(frame.matches("total=0").count(), 1, "{frame}");

        // Once the first consumer unmounts, the waiting second one takes over.
        first.set(false);
        settle(&mut t).await;
        tx.send(5).unwrap();
        settle(&mut t).await;
        settle(&mut t).await;
        let frame = t.frame_text();
        assert!(frame.contains("total=5"), "{frame}");
        assert!(!frame.contains("total=3"), "{frame}");
    }
}
