use anyhow::Context;
use futures_util::future::join_all;
use font8x8::{BASIC_FONTS, UnicodeFonts};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage, imageops::{self, FilterType}};
use std::{io::Cursor, time::Duration};
use sqlx::SqlitePool;
use twilight_http::Client as HttpClient;
use twilight_model::{
    channel::message::{
        Component, Embed,
        component::{ActionRow, Button, ButtonStyle, SelectMenu, SelectMenuOption, SelectMenuType},
        embed::{EmbedAuthor, EmbedField, EmbedFooter, EmbedImage, EmbedThumbnail},
    },
    guild::Member,
    http::attachment::Attachment,
    id::{
        Id,
        marker::{GuildMarker, UserMarker},
    },
};

use crate::{
    database::{
        models::{JailRecord, SavedRole},
        repository,
    },
    services::ratelimit::{self, Lane},
};

pub const PAGE_SIZE: i64 = 4;
const TERMINAL_IMAGE: &[u8] = include_bytes!("../assets/prisoner_terminal.png");
const IMAGE_FILENAME: &str = "prisoner_terminal.png";
const COLOR_TERMINAL: u32 = 0x1D_5B_A8;
const COLOR_RECORD: u32 = 0x29_7A_4C;
const BADGE_ICON: &str = "https://cdn.jsdelivr.net/gh/twitter/twemoji@latest/assets/72x72/1f6e1.png";

struct RosterImageEntry {
    display_name: String,
    user_id: String,
    record_id: i64,
    reason: String,
    arrested: String,
    expiry: String,
    moderator_id: String,
    avatar_url: String,
}

pub struct PrisonerPage {
    pub records: Vec<JailRecord>,
    pub names: Vec<String>,
    pub embeds: Vec<Embed>,
    pub components: Vec<Component>,
    pub attachments: Vec<Attachment>,
    pub page: usize,
    pub page_count: usize,
    pub total: i64,
}

pub async fn page(
    http: &HttpClient,
    pool: &SqlitePool,
    guild_id: Id<GuildMarker>,
    owner_id: Id<UserMarker>,
    requested_page: usize,
) -> anyhow::Result<PrisonerPage> {
    let guild_key = guild_id.to_string();
    let total = repository::count_active_jails(pool, &guild_key).await?;
    let page_count = usize::try_from((total + PAGE_SIZE - 1) / PAGE_SIZE)
        .unwrap_or(0)
        .max(1);
    let page = requested_page.clamp(1, page_count);
    let offset = i64::try_from(page - 1)
        .unwrap_or(i64::MAX)
        .saturating_mul(PAGE_SIZE);
    let records = repository::list_active_jails_page(pool, &guild_key, PAGE_SIZE, offset).await?;

    let user_ids = records
        .iter()
        .map(|record| parse_user_id(&record.user_id))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let members = join_all(
        user_ids
            .iter()
            .copied()
            .map(|user_id| load_member(http, guild_id, user_id)),
    )
    .await;

    let mut names = Vec::with_capacity(records.len());
    let mut cards = Vec::with_capacity(records.len());
    let mut roster_entries = Vec::with_capacity(records.len());
    for (index, ((record, user_id), member)) in
        records.iter().zip(user_ids).zip(members).enumerate()
    {
        let display_name = member
            .as_ref()
            .map(|member| {
                member
                    .nick
                    .as_deref()
                    .unwrap_or(&member.user.name)
                    .to_owned()
            })
            .unwrap_or_else(|| format!("Unknown member {}", record.user_id));
        let avatar = member
            .as_ref()
            .map(|member| avatar_url(user_id, member.user.avatar))
            .unwrap_or_else(|| default_avatar_url(user_id));
        names.push(display_name.clone());
        roster_entries.push(RosterImageEntry {
            display_name: display_name.clone(),
            user_id: record.user_id.clone(),
            record_id: record.id,
            reason: record.reason.as_deref().unwrap_or("No reason provided").to_owned(),
            arrested: short_date(&record.jailed_at),
            expiry: record.release_at.as_deref().map(short_date).unwrap_or_else(|| "Indefinite".to_owned()),
            moderator_id: record.moderator_id.clone(),
            avatar_url: avatar.clone(),
        });
        cards.push(roster_card(record, &display_name, &avatar, page, index + 1));
    }

    let mut embeds = vec![terminal_embed(
        "XP Jail Terminal | Active custody",
        &format!(
            "**{total}** active prisoner{} | Page **{page} of {page_count}**\nEach record includes the member profile, reason, arrest time, expiry, and moderator.",
            if total == 1 { "" } else { "s" }
        ),
    )];
    if total == 0 {
        embeds[0].description =
            Some("The custody roster is clear. No members are currently jailed.".to_owned());
    }
    embeds.extend(cards);

    let components = roster_components(guild_id, owner_id, page, page_count, &records);
    let attachments = roster_attachment(&roster_entries, page, page_count, total).await?;
    Ok(PrisonerPage {
        records,
        names,
        embeds,
        components,
        attachments,
        page,
        page_count,
        total,
    })
}

pub fn selection_embed(action: &str, page: usize, page_count: usize, total: i64) -> Embed {
    terminal_embed(
        if action == "inspect" {
            "XP Jail Terminal | Inspect record"
        } else {
            "XP Jail Terminal | Release member"
        },
        &format!(
            "Choose a prisoner from page **{page} of {page_count}**.\n{total} active record{} in this server.",
            if total == 1 { "" } else { "s" }
        ),
    )
}

pub async fn inspection_embeds(
    http: &HttpClient,
    pool: &SqlitePool,
    guild_id: Id<GuildMarker>,
    user_id: Id<UserMarker>,
) -> anyhow::Result<Vec<Embed>> {
    let guild_key = guild_id.to_string();
    let user_key = user_id.to_string();
    let record = repository::get_active_jail(pool, &guild_key, &user_key)
        .await?
        .context("That member is no longer in the active prisoner list")?;
    let saved_roles = repository::get_saved_roles(pool, record.id).await?;
    let overwrites = repository::get_overwrite_snapshots(pool, record.id).await?;
    let history = repository::get_jail_history(pool, &guild_key, &user_key).await?;
    let roles = match ratelimit::guard(Lane::Read, http.roles(guild_id)).await {
        Ok(response) => response.models().await.unwrap_or_default(),
        Err(error) => {
            tracing::debug!(
                ?error,
                "Could not load role names for a prisoner inspection"
            );
            Vec::new()
        }
    };
    let member = load_member(http, guild_id, user_id).await;
    let display_name = member
        .as_ref()
        .map(|member| {
            member
                .nick
                .as_deref()
                .unwrap_or(&member.user.name)
                .to_owned()
        })
        .unwrap_or_else(|| format!("Unknown member {user_id}"));
    let avatar = member
        .as_ref()
        .map(|member| avatar_url(user_id, member.user.avatar))
        .unwrap_or_else(|| default_avatar_url(user_id));
    let actor_id = parse_user_id(&record.moderator_id).ok();
    let actor_name = if let Some(actor_id) = actor_id {
        load_member(http, guild_id, actor_id)
            .await
            .map(|member| member.user.name)
            .unwrap_or_else(|| format!("Unknown moderator {actor_id}"))
    } else {
        format!("Unknown moderator {}", record.moderator_id)
    };

    let current_roles = member
        .as_ref()
        .map(|member| role_labels(&member.roles, &roles))
        .unwrap_or_else(|| "Member is not currently in the server".to_owned());
    let original_roles = role_snapshot_labels(&saved_roles, &roles);
    let history_text = history
        .iter()
        .take(8)
        .map(|item| {
            format!(
                "`#{}` {} | {} | {}",
                item.id,
                item.status,
                format_timestamp(&item.jailed_at),
                item.reason.as_deref().unwrap_or("No reason provided")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let overwrite_text = if overwrites.is_empty() {
        "No member-specific channel overwrites were saved for this sentence.".to_owned()
    } else {
        overwrites
            .iter()
            .map(|entry| {
                format!(
                    "Channel `{}` | allow `{}` | deny `{}`",
                    entry.channel_id, entry.allow_bits, entry.deny_bits
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut detail = Embed {
        author: Some(EmbedAuthor {
            icon_url: Some(BADGE_ICON.to_owned()),
            name: "JAILBOT / SUBJECT FILE".to_owned(),
            proxy_icon_url: None,
            url: None,
        }),
        color: Some(COLOR_RECORD),
        description: Some(format!(
            "Full active record for **{display_name}**. Member ID: `{user_id}` | guild `{guild_id}` | record `#{}`",
            record.id,
        )),
        fields: vec![
            EmbedField {
                inline: false,
                name: "Arrest details".to_owned(),
                value: format!(
                    "**Reason:** {}\n**Arrested:** {}\n**Expires:** {}\n**Moderator:** {actor_name} (`{}`)",
                    truncate(
                        record.reason.as_deref().unwrap_or("No reason provided"),
                        800
                    ),
                    format_timestamp(&record.jailed_at),
                    record
                        .release_at
                        .as_deref()
                        .map(format_timestamp)
                        .unwrap_or_else(|| "Indefinite".to_owned()),
                    record.moderator_id,
                ),
            },
            EmbedField {
                inline: true,
                name: "Current custody".to_owned(),
                value: format!(
                    "**Username:** {}\n**Status:** {}\n**In server:** {}\n**Current nickname:** {}\n**Current roles:** {}",
                    member
                        .as_ref()
                        .map(|member| member.user.name.as_str())
                        .unwrap_or("Unavailable"),
                    record.status,
                    if record.left_server { "No" } else { "Yes" },
                    member
                        .as_ref()
                        .and_then(|member| member.nick.as_deref())
                        .unwrap_or("None"),
                    truncate(&current_roles, 900),
                ),
            },
            EmbedField {
                inline: true,
                name: "Saved state".to_owned(),
                value: format!(
                    "**Original nickname:** {}\n**Original roles:** {}",
                    record.original_nickname.as_deref().unwrap_or("None"),
                    truncate(&original_roles, 900),
                ),
            },
            EmbedField {
                inline: false,
                name: "Sentence activity".to_owned(),
                value: format!(
                    "**Left server:** {}\n**Left at:** {}\n**Last rejoined:** {}\n**Rejoin count:** {}\n**Released at:** {}\n**Released by:** {}",
                    record.left_server,
                    record
                        .left_at
                        .as_deref()
                        .map(format_timestamp)
                        .unwrap_or_else(|| "Never".to_owned()),
                    record
                        .last_rejoined_at
                        .as_deref()
                        .map(format_timestamp)
                        .unwrap_or_else(|| "Never".to_owned()),
                    record.rejoin_count,
                    record
                        .released_at
                        .as_deref()
                        .map(format_timestamp)
                        .unwrap_or_else(|| "Not released".to_owned()),
                    record.released_by.as_deref().unwrap_or("Not released"),
                ),
            },
            EmbedField {
                inline: false,
                name: format!("Saved channel overwrites ({})", overwrites.len()),
                value: truncate(&overwrite_text, 1024),
            },
            EmbedField {
                inline: false,
                name: format!("Jail history ({})", history.len()),
                value: if history_text.is_empty() {
                    "No jail history found.".to_owned()
                } else {
                    truncate(&history_text, 1024)
                },
            },
        ],
        flags: None,
        footer: Some(EmbedFooter {
            icon_url: None,
            proxy_icon_url: None,
            text: format!("XP Jail Terminal | record #{}", record.id),
        }),
        image: None,
        kind: "rich".to_owned(),
        provider: None,
        thumbnail: Some(EmbedThumbnail {
            height: None,
            proxy_url: None,
            url: avatar,
            width: None,
        }),
        timestamp: None,
        title: Some(format!("Prisoner inspection | {display_name}")),
        url: None,
        video: None,
    };
    if history.len() > 8 {
        if let Some(field) = detail
            .fields
            .iter_mut()
            .find(|field| field.name.starts_with("Jail history"))
        {
            field
                .value
                .push_str(&format!("\n…and {} older records.", history.len() - 8));
        }
    }
    let mut banner = terminal_embed(
        "XP Jail Terminal | Record inspection",
        "Member details, current custody state, saved restoration data, and recent jail history.",
    );
    banner.thumbnail = None;
    detail.fields.shrink_to_fit();
    Ok(vec![banner, detail])
}

pub async fn profile(
    http: &HttpClient,
    guild_id: Id<GuildMarker>,
    user_id: Id<UserMarker>,
) -> (String, String) {
    let member = load_member(http, guild_id, user_id).await;
    let display_name = member
        .as_ref()
        .map(|member| {
            member
                .nick
                .as_deref()
                .unwrap_or(&member.user.name)
                .to_owned()
        })
        .unwrap_or_else(|| format!("Unknown member {user_id}"));
    let avatar = member
        .as_ref()
        .map(|member| avatar_url(user_id, member.user.avatar))
        .unwrap_or_else(|| default_avatar_url(user_id));
    (display_name, avatar)
}

pub fn inspect_components(
    guild_id: Id<GuildMarker>,
    owner_id: Id<UserMarker>,
    page: usize,
    user_id: Id<UserMarker>,
) -> Vec<Component> {
    row(vec![
        button(
            &format!(
                "prisoner:release_selected:{}:{}:{}:{}",
                guild_id, owner_id, page, user_id
            ),
            "Release this member",
            ButtonStyle::Danger,
            false,
        ),
        button(
            &format!("prisoner:back:{}:{}:{}", guild_id, owner_id, page),
            "Back to roster",
            ButtonStyle::Secondary,
            false,
        ),
    ])
}

pub fn confirmation_components(
    guild_id: Id<GuildMarker>,
    owner_id: Id<UserMarker>,
    page: usize,
    user_id: Id<UserMarker>,
) -> Vec<Component> {
    row(vec![
        button(
            &format!(
                "prisoner:confirm_release:{}:{}:{}:{}",
                guild_id, owner_id, page, user_id
            ),
            "Yes, release",
            ButtonStyle::Danger,
            false,
        ),
        button(
            &format!("prisoner:back:{}:{}:{}", guild_id, owner_id, page),
            "Cancel",
            ButtonStyle::Secondary,
            false,
        ),
    ])
}

pub fn selection_components(
    guild_id: Id<GuildMarker>,
    owner_id: Id<UserMarker>,
    page: usize,
    action: &str,
    records: &[JailRecord],
    names: &[String],
) -> Vec<Component> {
    let options: Vec<SelectMenuOption> = records
        .iter()
        .zip(names)
        .map(|(record, name)| SelectMenuOption {
            default: false,
            description: Some(truncate(
                &format!(
                    "{} | {}",
                    record.reason.as_deref().unwrap_or("No reason provided"),
                    short_date(&record.jailed_at)
                ),
                100,
            )),
            emoji: None,
            label: truncate(name, 100),
            value: record.user_id.clone(),
        })
        .collect();
    let custom_id = format!("prisoner:select_{action}:{guild_id}:{owner_id}:{page}");
    let select = Component::SelectMenu(SelectMenu {
        channel_types: None,
        custom_id,
        default_values: None,
        disabled: options.is_empty(),
        id: None,
        kind: SelectMenuType::Text,
        max_values: Some(1),
        min_values: Some(1),
        options: Some(options),
        placeholder: Some(
            if action == "inspect" {
                "Choose a prisoner to inspect"
            } else {
                "Choose a prisoner to release"
            }
            .to_owned(),
        ),
        required: None,
    });
    vec![
        Component::ActionRow(ActionRow {
            components: vec![select],
            id: None,
        }),
        Component::ActionRow(ActionRow {
            components: vec![Component::Button(button(
                &format!("prisoner:back:{guild_id}:{owner_id}:{page}"),
                "Back to roster",
                ButtonStyle::Secondary,
                false,
            ))],
            id: None,
        }),
    ]
}

pub fn confirm_release_embeds(record: &JailRecord, display_name: &str, avatar: &str) -> Vec<Embed> {
    let mut banner = terminal_embed(
        "XP Jail Terminal | Confirm release",
        "Review the selected prisoner before restoring their saved member state.",
    );
    banner.thumbnail = None;
    let mut card = Embed {
        author: Some(EmbedAuthor {
            icon_url: Some(BADGE_ICON.to_owned()),
            name: "JAILBOT / RELEASE REVIEW".to_owned(),
            proxy_icon_url: None,
            url: None,
        }),
        color: Some(COLOR_RECORD),
        description: Some(format!(
            "Release **{display_name}** (`{}`)? Their original nickname and restorable roles will be restored.",
            record.user_id
        )),
        fields: vec![
            EmbedField {
                inline: false,
                name: "Reason".to_owned(),
                value: truncate(
                    record.reason.as_deref().unwrap_or("No reason provided"),
                    1024,
                ),
            },
            EmbedField {
                inline: true,
                name: "Arrested".to_owned(),
                value: format_timestamp(&record.jailed_at),
            },
            EmbedField {
                inline: true,
                name: "Expiry".to_owned(),
                value: record
                    .release_at
                    .as_deref()
                    .map(format_timestamp)
                    .unwrap_or_else(|| "Indefinite".to_owned()),
            },
        ],
        flags: None,
        footer: Some(EmbedFooter {
            icon_url: None,
            proxy_icon_url: None,
            text: format!("Record #{} | confirm to proceed", record.id),
        }),
        image: None,
        kind: "rich".to_owned(),
        provider: None,
        thumbnail: Some(EmbedThumbnail {
            height: None,
            proxy_url: None,
            url: avatar.to_owned(),
            width: None,
        }),
        timestamp: None,
        title: Some("Are you sure?".to_owned()),
        url: None,
        video: None,
    };
    card.fields.shrink_to_fit();
    vec![banner, card]
}

pub fn terminal_attachment() -> Vec<Attachment> {
    let mut attachment =
        Attachment::from_bytes(IMAGE_FILENAME.to_owned(), TERMINAL_IMAGE.to_vec(), 0);
    attachment.description("Retro Windows XP-inspired prisoner roster terminal".to_owned());
    vec![attachment]
}

async fn roster_attachment(
    entries: &[RosterImageEntry],
    page: usize,
    page_count: usize,
    total: i64,
) -> anyhow::Result<Vec<Attachment>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent("Discord-Jailbot/0.1")
        .build()?;
    let avatars = join_all(entries.iter().map(|entry| fetch_avatar(&client, &entry.avatar_url))).await;
    let image = render_roster_image(entries, &avatars, page, page_count, total);
    let mut output = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image).write_to(&mut output, ImageFormat::Png)?;
    let mut attachment = Attachment::from_bytes(IMAGE_FILENAME.to_owned(), output.into_inner(), 0);
    attachment.description("Live prisoner roster with member portraits, IDs, sentence details, and custody records".to_owned());
    Ok(vec![attachment])
}

async fn fetch_avatar(client: &reqwest::Client, url: &str) -> Option<RgbaImage> {
    let bytes = client.get(url).send().await.ok()?.error_for_status().ok()?.bytes().await.ok()?;
    let decoded = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let side = decoded.width().min(decoded.height());
    if side == 0 { return None; }
    let left = (decoded.width() - side) / 2;
    let top = (decoded.height() - side) / 2;
    let square = imageops::crop_imm(&decoded, left, top, side, side).to_image();
    Some(imageops::resize(&square, 112, 112, FilterType::Lanczos3))
}

fn render_roster_image(
    entries: &[RosterImageEntry],
    avatars: &[Option<RgbaImage>],
    page: usize,
    page_count: usize,
    total: i64,
) -> RgbaImage {
    let mut canvas = RgbaImage::from_pixel(1200, 760, Rgba([17, 35, 48, 255]));
    let navy = Rgba([20, 49, 72, 255]);
    let panel = Rgba([12, 27, 35, 255]);
    let green = Rgba([112, 255, 164, 255]);
    let muted = Rgba([176, 205, 190, 255]);
    let white = Rgba([238, 246, 242, 255]);
    let line = Rgba([49, 105, 83, 255]);

    fill_rect(&mut canvas, 0, 0, 1200, 86, navy);
    draw_border(&mut canvas, 10, 8, 1180, 744, Rgba([190, 204, 207, 255]));
    draw_text(&mut canvas, 34, 24, "JAILBOT / PRISONER CONTROL", white, 3, 38);
    draw_text(&mut canvas, 36, 62, "SECURE DETENTION DATABASE", green, 1, 60);
    fill_rect(&mut canvas, 24, 98, 1152, 42, Rgba([27, 58, 68, 255]));
    draw_text(&mut canvas, 42, 114, "ACTIVE CUSTODY ROSTER", green, 2, 42);
    draw_text(&mut canvas, 850, 116, &format!("PAGE {page}/{page_count}  |  TOTAL {total}"), white, 1, 40);

    if entries.is_empty() {
        draw_border(&mut canvas, 30, 170, 1140, 500, panel);
        draw_text(&mut canvas, 390, 380, "NO ACTIVE PRISONERS", green, 3, 28);
    }

    for (index, entry) in entries.iter().take(4).enumerate() {
        let x = 28 + (index as u32 % 2) * 574;
        let y = 158 + (index as u32 / 2) * 270;
        fill_rect(&mut canvas, x, y, 552, 250, panel);
        draw_border(&mut canvas, x, y, 552, 250, line);
        fill_rect(&mut canvas, x + 2, y + 2, 548, 30, Rgba([28, 62, 70, 255]));
        draw_text(&mut canvas, x + 14, y + 11, &format!("CUSTODY RECORD #{:04}", entry.record_id), green, 1, 46);

        let avatar_x = x + 18;
        let avatar_y = y + 48;
        fill_rect(&mut canvas, avatar_x - 3, avatar_y - 3, 118, 118, Rgba([181, 196, 184, 255]));
        if let Some(Some(avatar)) = avatars.get(index) {
            imageops::overlay(&mut canvas, avatar, avatar_x as i64, avatar_y as i64);
        } else {
            fill_rect(&mut canvas, avatar_x, avatar_y, 112, 112, Rgba([35, 74, 62, 255]));
            draw_text(&mut canvas, avatar_x + 17, avatar_y + 47, "NO PHOTO", white, 1, 12);
        }

        let tx = x + 148;
        draw_text(&mut canvas, tx, y + 52, &entry.display_name, white, 2, 22);
        draw_text(&mut canvas, tx, y + 84, &format!("USER ID: {}", entry.user_id), muted, 1, 43);
        draw_text(&mut canvas, tx, y + 104, &format!("RECORD: #{}", entry.record_id), green, 1, 43);
        draw_text(&mut canvas, tx, y + 124, &format!("ARRESTED: {}", entry.arrested), muted, 1, 43);
        draw_text(&mut canvas, tx, y + 144, &format!("EXPIRES: {}", entry.expiry), muted, 1, 43);
        fill_rect(&mut canvas, x + 16, y + 174, 520, 1, line);
        draw_text(&mut canvas, x + 18, y + 188, &format!("REASON: {}", entry.reason), white, 1, 61);
        draw_text(&mut canvas, x + 18, y + 210, &format!("MODERATOR ID: {}", entry.moderator_id), muted, 1, 61);
    }

    fill_rect(&mut canvas, 24, 710, 1152, 26, Rgba([225, 228, 217, 255]));
    draw_text(&mut canvas, 38, 719, "AUTHORIZED STAFF VIEW  /  LIVE DATABASE SNAPSHOT", Rgba([35, 58, 70, 255]), 1, 65);
    canvas
}

fn fill_rect(image: &mut RgbaImage, x: u32, y: u32, width: u32, height: u32, color: Rgba<u8>) {
    let right = x.saturating_add(width).min(image.width());
    let bottom = y.saturating_add(height).min(image.height());
    for py in y.min(image.height())..bottom {
        for px in x.min(image.width())..right { image.put_pixel(px, py, color); }
    }
}

fn draw_border(image: &mut RgbaImage, x: u32, y: u32, width: u32, height: u32, color: Rgba<u8>) {
    fill_rect(image, x, y, width, 2, color);
    fill_rect(image, x, y, 2, height, color);
    fill_rect(image, x, y + height.saturating_sub(2), width, 2, color);
    fill_rect(image, x + width.saturating_sub(2), y, 2, height, color);
}

fn draw_text(image: &mut RgbaImage, x: u32, y: u32, value: &str, color: Rgba<u8>, scale: u32, max_chars: usize) {
    for (index, original) in value.chars().take(max_chars).enumerate() {
        let character = if original.is_ascii() { original.to_ascii_uppercase() } else { '?' };
        if let Some(glyph) = BASIC_FONTS.get(character).or_else(|| BASIC_FONTS.get('?')) {
            for (row, bits) in glyph.iter().enumerate() {
                for column in 0..8 {
                    if *bits & (1_u8 << column) != 0 {
                        fill_rect(image, x + (index as u32 * 9 + column as u32) * scale,
                            y + row as u32 * scale, scale, scale, color);
                    }
                }
            }
        }
    }
}

pub fn terminal_embed(title: &str, description: &str) -> Embed {
    Embed {
        author: Some(EmbedAuthor {
            icon_url: Some(BADGE_ICON.to_owned()),
            name: "JAILBOT / DETENTION DATABASE".to_owned(),
            proxy_icon_url: None,
            url: None,
        }),
        color: Some(COLOR_TERMINAL),
        description: Some(truncate(description, 4096)),
        fields: Vec::new(),
        flags: None,
        footer: Some(EmbedFooter {
            icon_url: Some(BADGE_ICON.to_owned()),
            proxy_icon_url: None,
            text: "PRISONER DATABASE | AUTHORIZED STAFF VIEW".to_owned(),
        }),
        image: Some(EmbedImage {
            height: Some(270),
            proxy_url: None,
            url: format!("attachment://{IMAGE_FILENAME}"),
            width: Some(900),
            content_type: None,
            placeholder: None,
            placeholder_version: None,
            flags: None,
        }),
        kind: "rich".to_owned(),
        provider: None,
        thumbnail: None,
        timestamp: None,
        title: Some(truncate(title, 256)),
        url: None,
        video: None,
    }
}

fn roster_components(
    guild_id: Id<GuildMarker>,
    owner_id: Id<UserMarker>,
    page: usize,
    page_count: usize,
    records: &[JailRecord],
) -> Vec<Component> {
    let inspect_disabled = records.is_empty();
    let action_row = row(vec![
        button(
            &format!("prisoner:inspect:{guild_id}:{owner_id}:{page}"),
            "Inspect",
            ButtonStyle::Primary,
            inspect_disabled,
        ),
        button(
            &format!("prisoner:release:{guild_id}:{owner_id}:{page}"),
            "Release",
            ButtonStyle::Danger,
            inspect_disabled,
        ),
    ]);
    let page_select = page_select_row(guild_id, owner_id, page, page_count);
    let navigation = row(vec![
        button(
            &format!(
                "prisoner:page:{guild_id}:{owner_id}:{}:previous",
                page.saturating_sub(1).max(1),
            ),
            "Previous page",
            ButtonStyle::Secondary,
            page <= 1,
        ),
        button(
            &format!(
                "prisoner:page:{guild_id}:{owner_id}:{}:next",
                (page + 1).min(page_count),
            ),
            "Next page",
            ButtonStyle::Secondary,
            page >= page_count,
        ),
    ]);
    let mut components = action_row;
    components.extend(page_select);
    components.extend(navigation);
    components
}

fn page_select_row(
    guild_id: Id<GuildMarker>,
    owner_id: Id<UserMarker>,
    page: usize,
    page_count: usize,
) -> Vec<Component> {
    let start = if page_count <= 25 {
        1
    } else {
        page.saturating_sub(12).max(1).min(page_count - 24)
    };
    let end = page_count.min(start + 24);
    let options = (start..=end)
        .map(|value| SelectMenuOption {
            default: false,
            description: Some(format!("Jump to page {value}")),
            emoji: None,
            label: format!("Page {value}"),
            value: value.to_string(),
        })
        .collect();
    vec![Component::ActionRow(ActionRow {
        components: vec![Component::SelectMenu(SelectMenu {
            channel_types: None,
            custom_id: format!("prisoner:choose_page:{guild_id}:{owner_id}"),
            default_values: None,
            disabled: page_count <= 1,
            id: None,
            kind: SelectMenuType::Text,
            max_values: Some(1),
            min_values: Some(1),
            options: Some(options),
            placeholder: Some(format!("Page {page} of {page_count}")),
            required: None,
        })],
        id: None,
    })]
}

fn roster_card(
    record: &JailRecord,
    display_name: &str,
    avatar: &str,
    page: usize,
    index: usize,
) -> Embed {
    Embed {
        author: Some(EmbedAuthor {
            icon_url: Some(BADGE_ICON.to_owned()),
            name: "JAILBOT / SUBJECT RECORD".to_owned(),
            proxy_icon_url: None,
            url: None,
        }),
        color: Some(COLOR_RECORD),
        description: Some(format!(
            "Member ID: `{}` | Record `#{}`",
            record.user_id, record.id
        )),
        fields: vec![
            EmbedField {
                inline: false,
                name: "Reason for arrest".to_owned(),
                value: truncate(
                    record.reason.as_deref().unwrap_or("No reason provided"),
                    1024,
                ),
            },
            EmbedField {
                inline: true,
                name: "Arrested".to_owned(),
                value: format_timestamp(&record.jailed_at),
            },
            EmbedField {
                inline: true,
                name: "Expiry".to_owned(),
                value: record
                    .release_at
                    .as_deref()
                    .map(format_timestamp)
                    .unwrap_or_else(|| "Indefinite".to_owned()),
            },
            EmbedField {
                inline: false,
                name: "Moderator".to_owned(),
                value: format!("<@{}>", record.moderator_id),
            },
        ],
        flags: None,
        footer: Some(EmbedFooter {
            icon_url: None,
            proxy_icon_url: None,
            text: format!("Page {page} | prisoner {index} of page"),
        }),
        image: None,
        kind: "rich".to_owned(),
        provider: None,
        thumbnail: Some(EmbedThumbnail {
            height: None,
            proxy_url: None,
            url: avatar.to_owned(),
            width: None,
        }),
        timestamp: None,
        title: Some(truncate(display_name, 256)),
        url: None,
        video: None,
    }
}

fn row(buttons: Vec<Button>) -> Vec<Component> {
    vec![Component::ActionRow(ActionRow {
        components: buttons.into_iter().map(Component::Button).collect(),
        id: None,
    })]
}

fn button(custom_id: &str, label: &str, style: ButtonStyle, disabled: bool) -> Button {
    Button {
        custom_id: Some(custom_id.to_owned()),
        disabled,
        emoji: None,
        id: None,
        label: Some(label.to_owned()),
        sku_id: None,
        style,
        url: None,
    }
}

async fn load_member(
    http: &HttpClient,
    guild_id: Id<GuildMarker>,
    user_id: Id<UserMarker>,
) -> Option<Member> {
    match ratelimit::guard(Lane::Read, http.guild_member(guild_id, user_id)).await {
        Ok(response) => match response.model().await {
            Ok(member) => Some(member),
            Err(error) => {
                tracing::debug!(?error, %user_id, "Could not load prisoner member profile");
                None
            }
        },
        Err(error) => {
            tracing::debug!(?error, %user_id, "Could not load prisoner member profile");
            None
        }
    }
}

fn role_labels(
    role_ids: &[Id<twilight_model::id::marker::RoleMarker>],
    roles: &[twilight_model::guild::Role],
) -> String {
    if role_ids.is_empty() {
        return "None".to_owned();
    }
    role_ids
        .iter()
        .map(|id| {
            roles
                .iter()
                .find(|role| role.id == *id)
                .map(|role| format!("{} (`{id}`)", role.name))
                .unwrap_or_else(|| format!("Unknown role `{id}`"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn role_snapshot_labels(saved: &[SavedRole], roles: &[twilight_model::guild::Role]) -> String {
    if saved.is_empty() {
        return "No restorable roles were saved".to_owned();
    }
    saved
        .iter()
        .map(|saved| {
            let label = roles
                .iter()
                .find(|role| role.id.get().to_string() == saved.role_id)
                .map(|role| role.name.as_str())
                .unwrap_or("Unknown role");
            format!(
                "{label} (`{}`, position {}, {})",
                saved.role_id,
                saved.role_position,
                if saved.restorable {
                    "restorable"
                } else {
                    "not restorable"
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_user_id(raw: &str) -> anyhow::Result<Id<UserMarker>> {
    Ok(Id::new(
        raw.parse::<u64>().context("Invalid prisoner user ID")?,
    ))
}

fn avatar_url(user_id: Id<UserMarker>, hash: Option<twilight_model::util::ImageHash>) -> String {
    match hash {
        Some(hash) => format!("https://cdn.discordapp.com/avatars/{user_id}/{hash}.png?size=128"),
        None => default_avatar_url(user_id),
    }
}

fn default_avatar_url(user_id: Id<UserMarker>) -> String {
    let index = (user_id.get() >> 22) % 6;
    format!("https://cdn.discordapp.com/embed/avatars/{index}.png")
}

fn format_timestamp(raw: &str) -> String {
    time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
        .map(|timestamp| {
            format!(
                "<t:{}:F> (<t:{}:R>)",
                timestamp.unix_timestamp(),
                timestamp.unix_timestamp()
            )
        })
        .unwrap_or_else(|_| format!("`{raw}`"))
}

fn short_date(raw: &str) -> String {
    raw.get(..10).unwrap_or(raw).to_owned()
}

fn truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut value: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    value.push('…');
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn roster_component_custom_ids_are_unique_on_first_and_last_pages() {
        for (page, page_count) in [(1, 1), (1, 2), (2, 2)] {
            let components = roster_components(Id::new(1), Id::new(2), page, page_count, &[]);
            let mut ids = HashSet::new();

            for component in components {
                let Component::ActionRow(row) = component else {
                    panic!("roster components should be action rows");
                };
                for component in row.components {
                    let custom_id = match component {
                        Component::Button(button) => button.custom_id,
                        Component::SelectMenu(menu) => Some(menu.custom_id),
                        _ => None,
                    };
                    if let Some(custom_id) = custom_id {
                        assert!(
                            ids.insert(custom_id.clone()),
                            "duplicate component custom ID: {custom_id}"
                        );
                    }
                }
            }
        }
    }
}
