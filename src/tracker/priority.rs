//! Priority labels such as priority:P1, where P0 is the most urgent. Priority stays a
//! label, which github.com sets in one click and every ticket read already returns, so
//! ordering by it costs no request.

use super::Ticket;
use crate::{
    error::{Error, Result},
    text::quote,
};
use std::{cmp::Ordering, collections::HashSet};

const PREFIX: &str = "priority:";
/// Any other priority:* label is an ordinary label.
const LOWEST: u8 = 3;

/// Read a label such as priority:P1 as 1. Label names ignore case on GitHub, so
/// priority:p1 counts too.
fn rank(label: &str) -> Option<u8> {
    let (prefix, value) = label.split_at_checked(PREFIX.len())?;
    let [b'P' | b'p', digit] = value.as_bytes() else {
        return None;
    };
    let level = digit.checked_sub(b'0')?;
    (prefix.eq_ignore_ascii_case(PREFIX) && level <= LOWEST).then_some(level)
}

fn name(rank: u8) -> String {
    format!("P{rank}")
}

/// Read a priority such as P1, ignoring case.
pub fn parse(value: &str) -> Result<String> {
    match rank(&format!("{PREFIX}{value}")) {
        Some(rank) => Ok(name(rank)),
        None => Err(Error::message(format!(
            "invalid priority {}: expected P0, P1, P2, or P3",
            quote(value)
        ))),
    }
}

impl Ticket {
    /// The distinct priorities of the ticket's labels, most urgent first.
    fn priority_ranks(&self) -> Vec<u8> {
        let mut ranks: Vec<_> = self.labels.iter().filter_map(|label| rank(label)).collect();
        ranks.sort_unstable();
        ranks.dedup();
        ranks
    }

    /// The most urgent of the ticket's priorities, such as P1. A ticket with several
    /// counts as its most urgent one.
    pub fn priority(&self) -> Option<String> {
        self.priority_ranks().first().copied().map(name)
    }

    /// The ticket's priorities when it has more than one, most urgent first.
    pub fn priority_conflicts(&self) -> Vec<String> {
        let ranks = self.priority_ranks();
        if ranks.len() < 2 {
            return Vec::new();
        }
        ranks.into_iter().map(name).collect()
    }

    /// The ticket's labels without its priority labels, which lists show in a column
    /// of their own.
    pub fn other_labels(&self) -> Vec<&str> {
        self.labels
            .iter()
            .filter(|label| rank(label).is_none())
            .map(String::as_str)
            .collect()
    }
}

/// Order tickets by priority. Within a priority, the tickets of an active epic, one
/// with a ticket in Doing, come first, so that agents finish an epic before starting
/// the next; otherwise the existing order stays. A ticket with no priority comes last.
pub fn most_urgent_first(tickets: &mut [Ticket], active_epics: &HashSet<i64>) {
    let active = |ticket: &Ticket| {
        ticket.parent_epic
            && ticket
                .parent
                .is_some_and(|parent| active_epics.contains(&parent))
    };
    let key = |ticket: &Ticket| {
        let rank = ticket.priority_ranks().first().copied();
        (rank.unwrap_or(u8::MAX), !active(ticket))
    };
    tickets.sort_by(|a, b| -> Ordering { key(a).cmp(&key(b)) });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(number: i64, labels: &[&str]) -> Ticket {
        Ticket {
            number,
            labels: labels.iter().map(ToString::to_string).collect(),
            ..Ticket::default()
        }
    }

    #[test]
    fn labels_set_a_priority() {
        for (labels, want, conflicts) in [
            (&["priority:P1"][..], Some("P1"), &[][..]),
            (&["PRIORITY:p0"], Some("P0"), &[]),
            (&["priority:P4", "priority:P", "priority:Px"], None, &[]),
            (&["priority:P10", "bug", "é"], None, &[]),
            (
                &["priority:P3", "priority:P1", "priority:p1"],
                Some("P1"),
                &["P1", "P3"],
            ),
        ] {
            let ticket = ticket(1, labels);
            assert_eq!(ticket.priority().as_deref(), want, "{labels:?}");
            assert_eq!(ticket.priority_conflicts(), conflicts);
        }
        assert_eq!(
            ticket(1, &["bug", "priority:P2", "priority:high"]).other_labels(),
            ["bug", "priority:high"]
        );
    }

    #[test]
    fn priorities_parse_in_either_case() {
        assert_eq!(parse("p2").unwrap(), "P2");
        for value in ["", "P4", "high", "2", "P"] {
            assert_eq!(
                parse(value).unwrap_err().to_string(),
                format!("invalid priority \"{value}\": expected P0, P1, P2, or P3")
            );
        }
    }

    #[test]
    fn urgent_tickets_and_started_epics_come_first() {
        let child = |number, epic, labels: &[&str]| Ticket {
            parent: Some(epic),
            parent_epic: true,
            ..ticket(number, labels)
        };
        let mut tickets = vec![
            ticket(1, &[]),
            ticket(2, &["priority:P1"]),
            child(3, 9, &["priority:P1"]),
            child(4, 8, &["priority:P1"]),
            ticket(5, &["priority:P0"]),
            child(6, 9, &[]),
            ticket(7, &["priority:P3"]),
        ];
        most_urgent_first(&mut tickets, &HashSet::from([9]));
        let order: Vec<_> = tickets.iter().map(|ticket| ticket.number).collect();
        assert_eq!(order, [5, 3, 2, 4, 7, 6, 1]);
    }
}
