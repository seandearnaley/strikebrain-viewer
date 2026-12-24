# GPUI tasks and events

Everything that touches `AppState` runs on one thread, so an order is a list of function calls. The model makes those calls itself: it asks what could happen next, tries each choice, and starts again for the next one.

```rust
// state/folders/orders.rs, declared with #[cfg(test)]
fn in_every_order(
    cx: &mut TestAppContext,
    start: impl Fn(&mut AppState, &mut Context<AppState>),
    check: impl Fn(&AppState, &str),
) {
    let mut choices: Vec<(usize, usize)> = Vec::new();
    loop {
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            start(state, cx);
            let mut order = Vec::new();
            loop {
                let ready = waiting(state);
                if ready.is_empty() {
                    break;
                }
                assert!(order.len() < 20, "never settles: {order:?}");
                if order.len() == choices.len() {
                    choices.push((0, ready.len()));
                }
                let (choice, _) = choices[order.len()];
                order.push(step(state, ready[choice], cx));
            }
            check(state, &order.join(", "));
        });
        while choices.pop_if(|(at, of)| *at + 1 == *of).is_some() {}
        let Some((next, _)) = choices.last_mut() else {
            return;
        };
        *next += 1;
    }
}
```

You write the two parts that are about your bug:

- `waiting(state)` lists what is still underway: folders to resolve or land, a load, a search.
- `step(state, what, cx)` calls the function the background task calls when that finishes, such as `reconcile_resolved_path` or `finish_scan`, and returns its name for the message.

All of it happens inside one `update`, so the app's own tasks never run and the only order is yours. To put a click, a Refresh or a second open among them, let `waiting` offer it until it has been used. Those are where the second bug in the same code tends to be, so add them before you call the model done.

`check` runs at the end of each order. Assert there that nothing is left waiting, along with what the user should see, and put the order in every message. What must hold all the time, such as "a call waits for exactly the paths still resolving", belongs after every `step`: it fails at the cause, not at the end.

`step` stands in for the task, so a mistake in the task's own wiring goes unseen. Add one test on the real tasks, with the same `check` and `#[gpui_kit::test(iterations = 50)]`.

If only one task can be under way at a time, you need no stand-in: leave the `update` after each event, and let the real task finish by calling `cx.run_until_parked()` as the step "it lands".

Work out what `check` expects from the events in the order, never from the app's own state. An app that is wrong agrees with itself, so a label compared with the map it sits on proves little.

If each order takes milliseconds, the window is probably drawing the view after every step. Take the view out of the window first.
