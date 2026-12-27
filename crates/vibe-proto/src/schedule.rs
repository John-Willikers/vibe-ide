//! Helpers for the schedule types (see [`crate::Schedule`]): checking a
//! [`Cadence`], and writing it as a crontab time spec
//! ([`Cadence::to_cron`]) or in words ([`Cadence::describe`]).

use crate::{Cadence, TimeOfDay, Weekday};

/// A run's timeout when [`crate::Schedule::timeout_secs`] is 0: 30 min.
pub const DEFAULT_TIMEOUT_SECS: u32 = 30 * 60;

/// [`crate::Schedule::notify`] when a saved schedule doesn't say: on.
pub fn notify_default() -> bool {
    true
}

impl Weekday {
    /// Monday first.
    pub const ALL: [Weekday; 7] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ];

    /// Cron's day-of-week number: Sunday 0, Monday 1 ... Saturday 6.
    pub fn cron_number(self) -> u8 {
        match self {
            Weekday::Sun => 0,
            Weekday::Mon => 1,
            Weekday::Tue => 2,
            Weekday::Wed => 3,
            Weekday::Thu => 4,
            Weekday::Fri => 5,
            Weekday::Sat => 6,
        }
    }

    /// "Monday".
    pub fn name(self) -> &'static str {
        match self {
            Weekday::Mon => "Monday",
            Weekday::Tue => "Tuesday",
            Weekday::Wed => "Wednesday",
            Weekday::Thu => "Thursday",
            Weekday::Fri => "Friday",
            Weekday::Sat => "Saturday",
            Weekday::Sun => "Sunday",
        }
    }

    /// "Mon".
    pub fn short(self) -> &'static str {
        &self.name()[..3]
    }
}

impl TimeOfDay {
    pub fn new(hour: u8, minute: u8) -> Self {
        Self { hour, minute }
    }
}

impl std::fmt::Display for TimeOfDay {
    /// "7:00", "19:05".
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{:02}", self.hour, self.minute)
    }
}

/// `days` without repeats, Monday first.
fn sorted_days(days: &[Weekday]) -> Vec<Weekday> {
    Weekday::ALL
        .into_iter()
        .filter(|d| days.contains(d))
        .collect()
}

/// "1st", "2nd", "3rd", "4th", "11th", "21st".
fn ordinal(n: u8) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// "a", "a and b", "a, b and c".
fn and_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Cron day numbers as a field: sorted, runs of 3+ as ranges ("1-5"),
/// every day as `*`.
fn cron_days(days: &[Weekday]) -> String {
    let mut nums: Vec<u8> = sorted_days(days)
        .into_iter()
        .map(Weekday::cron_number)
        .collect();
    if nums.len() == 7 {
        return "*".into();
    }
    nums.sort_unstable();
    let mut parts = Vec::new();
    let mut i = 0;
    while i < nums.len() {
        let mut j = i;
        while j + 1 < nums.len() && nums[j + 1] == nums[j] + 1 {
            j += 1;
        }
        if j - i >= 2 {
            parts.push(format!("{}-{}", nums[i], nums[j]));
        } else {
            parts.extend(nums[i..=j].iter().map(u8::to_string));
        }
        i = j + 1;
    }
    parts.join(",")
}

impl Cadence {
    /// Why this cadence can't be used, if it can't: an interval out of
    /// range, a bad time of day, no days, a day of the month outside 1-31.
    pub fn validate(&self) -> Result<(), String> {
        let time = |at: &TimeOfDay| {
            if at.hour > 23 || at.minute > 59 {
                Err(format!("{}:{:02} is not a time of day", at.hour, at.minute))
            } else {
                Ok(())
            }
        };
        match self {
            Cadence::EveryMinutes(n) if !(1..=59).contains(n) => {
                Err(format!("every {n} minutes: pick 1 to 59 minutes"))
            }
            Cadence::EveryHours(n) if !(1..=23).contains(n) => {
                Err(format!("every {n} hours: pick 1 to 23 hours"))
            }
            Cadence::EveryMinutes(_) | Cadence::EveryHours(_) => Ok(()),
            Cadence::Daily { at } => time(at),
            Cadence::Weekly { days, at } => {
                if days.is_empty() {
                    return Err("a weekly schedule needs at least one day".into());
                }
                time(at)
            }
            Cadence::Monthly { day, at } => {
                if !(1..=31).contains(day) {
                    return Err(format!("day {day} of the month: pick 1 to 31"));
                }
                time(at)
            }
        }
    }

    /// The five time fields of a crontab line (`minute hour day-of-month
    /// month day-of-week`), e.g. `0 7 * * 1-5`. Assumes [`validate`]
    /// passed.
    ///
    /// [`validate`]: Cadence::validate
    pub fn to_cron(&self) -> String {
        match self {
            Cadence::EveryMinutes(1) => "* * * * *".into(),
            Cadence::EveryMinutes(n) => format!("*/{n} * * * *"),
            Cadence::EveryHours(1) => "0 * * * *".into(),
            Cadence::EveryHours(n) => format!("0 */{n} * * *"),
            Cadence::Daily { at } => format!("{} {} * * *", at.minute, at.hour),
            Cadence::Weekly { days, at } => {
                format!("{} {} * * {}", at.minute, at.hour, cron_days(days))
            }
            Cadence::Monthly { day, at } => format!("{} {} {day} * *", at.minute, at.hour),
        }
    }

    /// In words, e.g. "Every weekday at 7:00", "Every 15 minutes", "On the
    /// 1st of every month at 9:30".
    pub fn describe(&self) -> String {
        match self {
            Cadence::EveryMinutes(1) => "Every minute".into(),
            Cadence::EveryMinutes(n) => format!("Every {n} minutes"),
            Cadence::EveryHours(1) => "Every hour".into(),
            Cadence::EveryHours(n) => format!("Every {n} hours"),
            Cadence::Daily { at } => format!("Every day at {at}"),
            Cadence::Weekly { days, at } => {
                let days = sorted_days(days);
                let weekdays = &Weekday::ALL[..5];
                let which = if days.len() == 7 {
                    "day".to_string()
                } else if days == weekdays {
                    "weekday".to_string()
                } else if days == [Weekday::Sat, Weekday::Sun] {
                    "Saturday and Sunday".to_string()
                } else if let [one] = days[..] {
                    one.name().to_string()
                } else {
                    let names: Vec<&str> = days.iter().map(|d| d.short()).collect();
                    and_list(&names)
                };
                format!("Every {which} at {at}")
            }
            Cadence::Monthly { day, at } => {
                format!("On the {} of every month at {at}", ordinal(*day))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Weekday::*;

    fn at(h: u8, m: u8) -> TimeOfDay {
        TimeOfDay::new(h, m)
    }

    #[test]
    fn to_cron_covers_every_cadence() {
        let cases = [
            (Cadence::EveryMinutes(1), "* * * * *"),
            (Cadence::EveryMinutes(15), "*/15 * * * *"),
            (Cadence::EveryHours(1), "0 * * * *"),
            (Cadence::EveryHours(6), "0 */6 * * *"),
            (Cadence::Daily { at: at(7, 0) }, "0 7 * * *"),
            (Cadence::Daily { at: at(0, 5) }, "5 0 * * *"),
            (
                Cadence::Weekly {
                    days: vec![Mon, Tue, Wed, Thu, Fri],
                    at: at(7, 0),
                },
                "0 7 * * 1-5",
            ),
            (
                Cadence::Weekly {
                    days: vec![Fri, Mon, Wed, Mon],
                    at: at(18, 30),
                },
                "30 18 * * 1,3,5",
            ),
            (
                Cadence::Weekly {
                    days: vec![Sun, Sat],
                    at: at(9, 0),
                },
                "0 9 * * 0,6",
            ),
            (
                Cadence::Weekly {
                    days: vec![Sun, Mon, Tue, Thu],
                    at: at(9, 0),
                },
                "0 9 * * 0-2,4",
            ),
            (
                Cadence::Weekly {
                    days: Weekday::ALL.to_vec(),
                    at: at(9, 0),
                },
                "0 9 * * *",
            ),
            (
                Cadence::Monthly {
                    day: 1,
                    at: at(9, 30),
                },
                "30 9 1 * *",
            ),
        ];
        for (cadence, cron) in cases {
            assert_eq!(cadence.validate(), Ok(()), "{cadence:?}");
            assert_eq!(cadence.to_cron(), cron, "{cadence:?}");
        }
    }

    #[test]
    fn describe_reads_like_a_person_wrote_it() {
        let cases = [
            (Cadence::EveryMinutes(1), "Every minute"),
            (Cadence::EveryMinutes(15), "Every 15 minutes"),
            (Cadence::EveryHours(1), "Every hour"),
            (Cadence::EveryHours(2), "Every 2 hours"),
            (Cadence::Daily { at: at(19, 5) }, "Every day at 19:05"),
            (
                Cadence::Weekly {
                    days: vec![Fri, Thu, Wed, Tue, Mon],
                    at: at(7, 0),
                },
                "Every weekday at 7:00",
            ),
            (
                Cadence::Weekly {
                    days: vec![Sun, Sat],
                    at: at(10, 0),
                },
                "Every Saturday and Sunday at 10:00",
            ),
            (
                Cadence::Weekly {
                    days: vec![Wed],
                    at: at(8, 15),
                },
                "Every Wednesday at 8:15",
            ),
            (
                Cadence::Weekly {
                    days: vec![Fri, Mon, Wed],
                    at: at(8, 0),
                },
                "Every Mon, Wed and Fri at 8:00",
            ),
            (
                Cadence::Weekly {
                    days: Weekday::ALL.to_vec(),
                    at: at(8, 0),
                },
                "Every day at 8:00",
            ),
            (
                Cadence::Monthly {
                    day: 1,
                    at: at(9, 30),
                },
                "On the 1st of every month at 9:30",
            ),
            (
                Cadence::Monthly {
                    day: 22,
                    at: at(9, 30),
                },
                "On the 22nd of every month at 9:30",
            ),
            (
                Cadence::Monthly {
                    day: 13,
                    at: at(0, 0),
                },
                "On the 13th of every month at 0:00",
            ),
        ];
        for (cadence, text) in cases {
            assert_eq!(cadence.describe(), text, "{cadence:?}");
        }
    }

    #[test]
    fn validate_refuses_what_no_backend_can_run() {
        let bad = [
            Cadence::EveryMinutes(0),
            Cadence::EveryMinutes(60),
            Cadence::EveryHours(0),
            Cadence::EveryHours(24),
            Cadence::Daily { at: at(24, 0) },
            Cadence::Daily { at: at(7, 60) },
            Cadence::Weekly {
                days: vec![],
                at: at(7, 0),
            },
            Cadence::Monthly {
                day: 0,
                at: at(7, 0),
            },
            Cadence::Monthly {
                day: 32,
                at: at(7, 0),
            },
        ];
        for c in bad {
            assert!(c.validate().is_err(), "{c:?}");
        }
    }
}
