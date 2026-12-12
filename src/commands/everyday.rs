use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::id::Id;
use twilight_model::id::marker::UserMarker;

#[derive(CommandModel, CreateCommand)]
#[command(name = "avatar", desc = "Show a user's avatar")]
pub struct AvatarCommand {
    /// The user whose avatar you want to see. Defaults to you.
    pub user: Option<Id<UserMarker>>,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "userinfo", desc = "Show basic information about a user")]
pub struct UserInfoCommand {
    /// The user to look up. Defaults to you.
    pub user: Option<Id<UserMarker>>,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "serverinfo", desc = "Show information about this server")]
pub struct ServerInfoCommand;

#[derive(CommandModel, CreateCommand)]
#[command(name = "roll", desc = "Roll a die with the requested number of sides")]
pub struct RollCommand {
    /// Number of sides (2-1000000). Defaults to 6.
    #[command(min_value = 2, max_value = 1000000)]
    pub sides: Option<i64>,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "coinflip", desc = "Flip a coin")]
pub struct CoinFlipCommand;

#[derive(CommandModel, CreateCommand)]
#[command(name = "choose", desc = "Choose randomly from a list separated by |")]
pub struct ChooseCommand {
    /// Options separated by |, such as pizza | tacos | sushi.
    #[command(min_length = 3, max_length = 1000)]
    pub options: String,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "uptime", desc = "Show how long the bot has been running")]
pub struct UptimeCommand;

pub fn parse_choices(raw: &str) -> anyhow::Result<Vec<&str>> {
    let options = raw
        .split('|')
        .map(str::trim)
        .filter(|option| !option.is_empty())
        .collect::<Vec<_>>();
    if !(2..=25).contains(&options.len()) {
        anyhow::bail!("Provide between 2 and 25 non-empty options, separated by `|`.");
    }
    Ok(options)
}

pub fn roll(sides: i64, entropy: u128) -> Option<i64> {
    (2..=1_000_000)
        .contains(&sides)
        .then(|| (entropy % sides as u128 + 1) as i64)
}

#[cfg(test)]
mod tests {
    use super::{parse_choices, roll};

    #[test]
    fn choices_are_trimmed_and_empty_entries_are_ignored() {
        assert_eq!(
            parse_choices(" pizza | | tacos ").unwrap(),
            vec!["pizza", "tacos"]
        );
        assert!(parse_choices("only one").is_err());
    }

    #[test]
    fn die_roll_stays_within_requested_bounds() {
        assert_eq!(roll(20, 0), Some(1));
        assert_eq!(roll(20, 19), Some(20));
        assert_eq!(roll(1, 0), None);
    }
}
