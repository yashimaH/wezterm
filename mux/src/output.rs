//! Lets urgent readers look at a pane while it is processing a lot of output.
use std::sync::atomic::{AtomicUsize, Ordering};
use termwiz::escape::Action;

/// How much output to apply between checks for an urgent reader, in the unit
/// of `action_cost`. Takes about 1ms.
const SLICE_COST: usize = 8 * 1024;

static URGENT_READS: AtomicUsize = AtomicUsize::new(0);

/// Panes yield to other threads in the middle of their output while this is
/// alive. Use it on the main thread when looking at many panes in a row:
/// waiting for a whole buffer of output for each of them adds up.
///
/// Yielding isn't the default because it lets the GUI paint more often, which
/// slows down the output.
pub struct UrgentRead(());

impl UrgentRead {
    pub fn new() -> Self {
        URGENT_READS.fetch_add(1, Ordering::Relaxed);
        Self(())
    }

    pub(crate) fn is_pending() -> bool {
        URGENT_READS.load(Ordering::Relaxed) > 0
    }
}

impl Drop for UrgentRead {
    fn drop(&mut self) {
        URGENT_READS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Estimates how long an action takes. Neither the number of actions nor the
/// amount of text is enough by itself: a run of text is a single action, and
/// colorful output consists of many actions with little text.
fn action_cost(action: &Action) -> usize {
    16 + match action {
        Action::PrintString(text) => text.len(),
        _ => 0,
    }
}

/// Splits actions into slices that don't take long to apply.
/// An action is never split: cutting a run of text could separate a character
/// from the combining characters that follow it.
pub(crate) fn slice_actions(actions: Vec<Action>) -> impl Iterator<Item = Vec<Action>> {
    let mut actions = actions.into_iter();
    std::iter::from_fn(move || {
        let mut slice = vec![];
        let mut cost = 0;
        while cost < SLICE_COST {
            let Some(action) = actions.next() else {
                break;
            };
            cost += action_cost(&action);
            slice.push(action);
        }
        (!slice.is_empty()).then_some(slice)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use termwiz::escape::parser::Parser;

    fn parse(output: &str) -> Vec<Action> {
        let mut actions = vec![];
        Parser::new().parse(output.as_bytes(), |action| action.append_to(&mut actions));
        actions
    }

    #[test]
    fn slices_keep_all_actions_in_order() {
        let actions = parse(&"\x1b[31mred\x1b[m plain\r\n".repeat(5000));
        let slices: Vec<_> = slice_actions(actions.clone()).collect();
        assert!(slices.len() > 1);
        for slice in &slices {
            let cost: usize = slice.iter().map(action_cost).sum();
            // The last action may exceed the limit
            assert!(cost < SLICE_COST + 1024, "cost {cost}");
        }
        assert_eq!(slices.concat(), actions);
        assert_eq!(slice_actions(vec![]).count(), 0);
    }

    #[test]
    fn slices_do_not_split_text() {
        // e + combining acute accent
        let text = "e\u{301}".repeat(SLICE_COST);
        let slices: Vec<_> = slice_actions(parse(&format!("{text}\r\n{text}"))).collect();
        let texts: Vec<_> = slices
            .iter()
            .flatten()
            .filter_map(|action| match action {
                Action::PrintString(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(texts, [&text, &text]);
        assert_eq!(slices.len(), 2);
    }
}
