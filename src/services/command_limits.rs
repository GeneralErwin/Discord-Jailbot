use std::{
    collections::{HashMap, VecDeque},
    sync::OnceLock,
    time::{Duration, Instant},
};

use tokio::sync::Mutex;

const USER_COOLDOWN: Duration = Duration::from_secs(1);
const GUILD_WINDOW: Duration = Duration::from_secs(60);
const MAX_GUILD_COMMANDS_PER_WINDOW: usize = 240;

#[derive(Default)]
struct State {
    user_cooldowns: HashMap<u64, Instant>,
    guild_requests: HashMap<u64, VecDeque<Instant>>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

pub async fn check(guild_id: Option<u64>, user_id: u64) -> Option<Duration> {
    let mut state = state().lock().await;
    check_at(&mut state, guild_id, user_id, Instant::now())
}

fn check_at(
    state: &mut State,
    guild_id: Option<u64>,
    user_id: u64,
    now: Instant,
) -> Option<Duration> {
    state
        .user_cooldowns
        .retain(|_, next_allowed| *next_allowed > now);
    state.guild_requests.retain(|_, requests| {
        while requests
            .front()
            .is_some_and(|previous| now.duration_since(*previous) >= GUILD_WINDOW)
        {
            requests.pop_front();
        }
        !requests.is_empty()
    });

    if let Some(next_allowed) = state.user_cooldowns.get(&user_id) {
        if *next_allowed > now {
            return Some(*next_allowed - now);
        }
    }

    if let Some(guild_id) = guild_id {
        if let Some(requests) = state.guild_requests.get(&guild_id) {
            if requests.len() >= MAX_GUILD_COMMANDS_PER_WINDOW {
                if let Some(first_request) = requests.front() {
                    return Some(GUILD_WINDOW.saturating_sub(now.duration_since(*first_request)));
                }
            }
        }
    }

    state.user_cooldowns.insert(user_id, now + USER_COOLDOWN);
    if let Some(guild_id) = guild_id {
        state
            .guild_requests
            .entry(guild_id)
            .or_default()
            .push_back(now);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{GUILD_WINDOW, MAX_GUILD_COMMANDS_PER_WINDOW, State, check_at};
    use std::time::{Duration, Instant};

    #[test]
    fn limits_repeated_user_commands_and_resets_after_cooldown() {
        let mut state = State::default();
        let now = Instant::now();

        assert_eq!(check_at(&mut state, Some(1), 10, now), None);
        assert_eq!(
            check_at(&mut state, Some(1), 10, now + Duration::from_millis(500)),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            check_at(&mut state, Some(1), 10, now + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn limits_guild_bursts_without_affecting_other_guilds() {
        let mut state = State::default();
        let now = Instant::now();

        for user_id in 0..MAX_GUILD_COMMANDS_PER_WINDOW as u64 {
            assert_eq!(check_at(&mut state, Some(1), user_id, now), None);
        }
        assert_eq!(
            check_at(
                &mut state,
                Some(1),
                MAX_GUILD_COMMANDS_PER_WINDOW as u64,
                now
            ),
            Some(GUILD_WINDOW)
        );
        assert_eq!(check_at(&mut state, Some(2), 999, now), None);
    }
}
