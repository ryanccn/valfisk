// SPDX-FileCopyrightText: 2024 Ryan Cao <hello@ryanccn.dev>
//
// SPDX-License-Identifier: AGPL-3.0-only

use std::{
    collections::HashMap,
    str::FromStr,
    sync::{Arc, LazyLock, Mutex, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use eyre::{Result, eyre};
use poise::serenity_prelude::{self as serenity, Mentionable as _};

use crate::{config::GuildConfig, storage::Storage};

static LOCKS: LazyLock<Mutex<HashMap<serenity::MessageId, Weak<AsyncMutex<()>>>>> =
    LazyLock::new(Mutex::default);

async fn lock(message: serenity::MessageId) -> OwnedMutexGuard<()> {
    let lock = {
        let mut locks = LOCKS.lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);

        let lock = locks
            .get(&message)
            .and_then(Weak::upgrade)
            .unwrap_or_default();
        locks.insert(message, Arc::downgrade(&lock));
        lock
    };

    lock.lock_owned().await
}

async fn delete_starboard_message(
    ctx: &serenity::Context,
    storage: &Storage,
    starboard: serenity::GenericChannelId,
    starboard_id: serenity::MessageId,
    message_id: serenity::MessageId,
) -> Result<()> {
    if let Err(err) = starboard
        .delete_message(&ctx.http, starboard_id, None)
        .await
        && !matches!(
            &err,
            serenity::Error::Http(serenity::HttpError::UnsuccessfulRequest(response))
                if response.error.code == serenity::JsonErrorCode::UnknownMessage
        )
    {
        tracing::warn!("{err:?}");
        return Ok(());
    }

    storage.del_starboard(message_id).await?;

    tracing::debug!(
        starboard_id = starboard_id.get(),
        message_id = message_id.get(),
        "deleted starboard message"
    );

    Ok(())
}

async fn get_starboard_channel(
    ctx: &serenity::Context,
    guild_config: &GuildConfig,
    channel: serenity::GenericChannelId,
    guild: &serenity::PartialGuild,
) -> Result<Option<serenity::GenericChannelId>> {
    let Some(channel) = channel
        .to_channel(&ctx, Some(guild.id))
        .await
        .ok()
        .and_then(|ch| ch.guild())
    else {
        return Ok(None);
    };

    if guild_config.private_category.is_some()
        && guild_config.private_category == channel.parent_id.map(|id| id.widen())
    {
        return Ok(guild_config.private_starboard_channel);
    }

    let everyone_role = guild
        .roles
        .get(&guild.id.everyone_role())
        .ok_or_else(|| eyre!("could not obtain @everyone role"))?;

    let guild_category = match &channel.parent_id {
        Some(parent_id) => Some(parent_id.to_guild_channel(&ctx, Some(guild.id)).await?),
        None => None,
    };

    if channel.permission_overwrites.iter().any(|p| {
        p.kind == serenity::PermissionOverwriteType::Role(everyone_role.id)
            && (p.allow.view_channel())
    }) || !channel.permission_overwrites.iter().any(|p| {
        p.kind == serenity::PermissionOverwriteType::Role(everyone_role.id)
            && (p.deny.view_channel())
    }) && !guild_category.as_ref().is_some_and(|cat| {
        cat.permission_overwrites.iter().any(|p| {
            p.kind == serenity::PermissionOverwriteType::Role(everyone_role.id)
                && (p.deny.view_channel())
        })
    }) && everyone_role.permissions.view_channel()
    {
        return Ok(guild_config.starboard_channel);
    }

    Ok(None)
}

#[derive(Default, Debug)]
pub enum StarboardEmojis {
    Any,
    Allowlist(Vec<String>),
    #[default]
    None,
}

impl StarboardEmojis {
    pub fn allow(
        &self,
        guild_emojis: &[serenity::EmojiId],
        reaction: &serenity::MessageReaction,
    ) -> bool {
        match self {
            Self::Any => true,
            Self::Allowlist(list) => match &reaction.reaction_type {
                serenity::ReactionType::Custom { id, .. } => {
                    guild_emojis.contains(id) && list.contains(&id.to_string())
                }
                serenity::ReactionType::Unicode(fixed_string) => {
                    list.contains(&fixed_string.to_string())
                }
                _ => false,
            },
            Self::None => false,
        }
    }
}

impl FromStr for StarboardEmojis {
    type Err = eyre::Report;
    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();

        if s == "*" {
            Ok(Self::Any)
        } else if s.is_empty() {
            Ok(Self::None)
        } else {
            Ok(Self::Allowlist(
                s.split(',')
                    .map(|c| c.trim().to_owned())
                    .collect::<Vec<_>>(),
            ))
        }
    }
}

impl<'de> serde::Deserialize<'de> for StarboardEmojis {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = <&str>::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

fn get_significant_reactions<'a>(
    guild_config: &GuildConfig,
    guild_emojis: &[serenity::EmojiId],
    message: &'a serenity::Message,
    threshold: u64,
) -> Vec<(&'a serenity::ReactionType, u64)> {
    let allowed_emojis = guild_config
        .starboard_emojis
        .as_deref()
        .unwrap_or_default()
        .parse::<StarboardEmojis>()
        .unwrap_or_default();

    let mut collected_reactions: Vec<(&serenity::ReactionType, u64)> = message
        .reactions
        .iter()
        .filter(|r| r.count >= threshold && allowed_emojis.allow(guild_emojis, r))
        .map(|r| (&r.reaction_type, r.count))
        .collect();

    collected_reactions.sort_by_cached_key(|i| match &i.0 {
        serenity::ReactionType::Custom { id, .. } => id.get().to_string(),
        serenity::ReactionType::Unicode(str) => str.to_string(),
        _ => "unknown".to_owned(),
    });

    collected_reactions
}

fn serialize_reactions(reactions: &[(&serenity::ReactionType, u64)]) -> String {
    let reaction_string = reactions
        .iter()
        .map(|r| format!("{} {}", r.0, r.1))
        .collect::<Vec<_>>()
        .join("  ");

    format!("**{reaction_string}**")
}

async fn make_message_container<'a>(
    ctx: &'a serenity::Context,
    message: &'a serenity::Message,
    guild: serenity::GuildId,
) -> serenity::CreateContainer<'a> {
    let mut container = serenity::CreateContainer::new(vec![
        serenity::CreateContainerComponent::TextDisplay(serenity::CreateTextDisplay::new(format!(
            "-# {} *in* {}",
            message.author.mention(),
            message.channel_id.mention(),
        ))),
        serenity::CreateContainerComponent::TextDisplay(serenity::CreateTextDisplay::new(
            if message.content.is_empty() {
                "*No content*"
            } else {
                &message.content
            },
        )),
    ]);

    let image_attachments = message
        .attachments
        .iter()
        .filter(|att| {
            att.content_type
                .as_ref()
                .is_some_and(|ct| ct.starts_with("image/"))
        })
        .take(10)
        .collect::<Vec<_>>();

    if !image_attachments.is_empty() {
        container = container.add_component(serenity::CreateContainerComponent::MediaGallery(
            serenity::CreateMediaGallery::new(
                image_attachments
                    .iter()
                    .map(|att| {
                        serenity::CreateMediaGalleryItem::new(
                            serenity::CreateUnfurledMediaItem::new(&att.url),
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
        ));
    }

    container = container
        .add_component(serenity::CreateContainerComponent::TextDisplay(
            serenity::CreateTextDisplay::new(format!(
                "-# {}",
                serenity::FormattedTimestamp::new(message.timestamp, None),
            )),
        ))
        .accent_color(0xffd43b);

    if let Ok(member) = guild.member(&ctx, message.author.id).await
        && let Some(mut roles) = member.roles(&ctx.cache)
    {
        roles.retain(|r| r.colour.0 != 0);
        roles.sort_unstable_by_key(|r| r.position);

        if let Some(role) = roles.last() {
            container = container.accent_color(role.colour);
        }
    }

    container
}

const DEFAULT_THRESHOLD: u64 = 3;

#[tracing::instrument(skip_all, fields(message_id = message_id.get()))]
pub async fn handle(
    ctx: &serenity::Context,
    guild_id: Option<serenity::GuildId>,
    channel_id: serenity::GenericChannelId,
    message_id: serenity::MessageId,
) -> Result<()> {
    if jiff::Timestamp::now() >= *message_id.created_at() + jiff::SignedDuration::from_hours(24 * 7)
    {
        return Ok(());
    }

    if let Some(guild_id) = guild_id
        && let Some(storage) = &ctx.data::<crate::Data>().storage
    {
        let _guard = lock(message_id).await;

        let message = &ctx.http.get_message(channel_id, message_id).await?;
        let guild_config = storage.get_config(guild_id).await?;
        let partial_guild = guild_id.to_partial_guild(&ctx).await?;

        if let Some(starboard) =
            get_starboard_channel(ctx, &guild_config, message.channel_id, &partial_guild).await?
        {
            let threshold = if Some(starboard) == guild_config.private_starboard_channel {
                guild_config
                    .private_starboard_threshold
                    .or(guild_config.starboard_threshold)
                    .unwrap_or(DEFAULT_THRESHOLD)
            } else {
                guild_config
                    .starboard_threshold
                    .unwrap_or(DEFAULT_THRESHOLD)
            };

            let guild_emojis = partial_guild
                .emojis
                .iter()
                .map(|e| e.id)
                .collect::<Vec<_>>();

            let significant_reactions =
                get_significant_reactions(&guild_config, &guild_emojis, message, threshold);

            let existing = storage.get_starboard(message.id).await?.map(|s| s.into());

            if significant_reactions.is_empty() {
                if let Some(existing_starboard_message) = existing {
                    delete_starboard_message(
                        ctx,
                        storage,
                        starboard,
                        existing_starboard_message,
                        message_id,
                    )
                    .await?;
                }

                return Ok(());
            }

            let components = [
                serenity::CreateComponent::TextDisplay(serenity::CreateTextDisplay::new(
                    serialize_reactions(&significant_reactions),
                )),
                serenity::CreateComponent::Container(
                    make_message_container(ctx, message, guild_id).await,
                ),
                serenity::CreateComponent::ActionRow(serenity::CreateActionRow::Buttons(
                    vec![
                        serenity::CreateButton::new_link(
                            message_id.link(channel_id, Some(guild_id)).to_string(),
                        )
                        .label("Go to message"),
                    ]
                    .into(),
                )),
            ];

            if let Some(existing_starboard_message) = existing {
                starboard
                    .edit_message(
                        &ctx.http,
                        existing_starboard_message,
                        serenity::EditMessage::default()
                            .allowed_mentions(serenity::CreateAllowedMentions::new())
                            .components(&components),
                    )
                    .await?;

                tracing::debug!(
                    starboard_id = existing_starboard_message.get(),
                    message_id = message.id.get(),
                    "edited starboard message"
                );
            } else {
                let starboard_message = starboard
                    .send_message(
                        &ctx.http,
                        serenity::CreateMessage::default()
                            .flags(serenity::MessageFlags::IS_COMPONENTS_V2)
                            .allowed_mentions(serenity::CreateAllowedMentions::new())
                            .components(&components),
                    )
                    .await?;

                storage
                    .set_starboard(message.id, &starboard_message.id.get())
                    .await?;

                tracing::debug!(
                    starboard_id = starboard_message.id.get(),
                    message_id = message.id.get(),
                    "created starboard message"
                );
            }
        }
    }

    Ok(())
}

#[tracing::instrument(skip(ctx))]
pub async fn handle_deletion(
    ctx: &serenity::Context,
    deleted_message_id: serenity::MessageId,
    channel_id: serenity::GenericChannelId,
    guild_id: Option<serenity::GuildId>,
) -> Result<()> {
    let _guard = lock(deleted_message_id).await;

    if let Some(guild_id) = guild_id
        && let Some(storage) = &ctx.data::<crate::Data>().storage
        && let Some(starboard_id) = storage.get_starboard(deleted_message_id).await?
    {
        let guild_config = storage.get_config(guild_id).await?;
        let partial_guild = guild_id.to_partial_guild(&ctx).await?;

        if let Some(starboard_channel) =
            get_starboard_channel(ctx, &guild_config, channel_id, &partial_guild).await?
        {
            delete_starboard_message(
                ctx,
                storage,
                starboard_channel,
                starboard_id.into(),
                deleted_message_id,
            )
            .await?;
        }
    }

    Ok(())
}
