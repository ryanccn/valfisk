// SPDX-FileCopyrightText: 2025 Ryan Cao <hello@ryanccn.dev>
//
// SPDX-License-Identifier: AGPL-3.0-only

use poise::serenity_prelude as serenity;

use crate::{commands, config::CONFIG, handlers, storage::log::MessageLog};

fn validate_commands(commands: &[poise::Command<crate::Data, eyre::Report>]) {
    if !commands.iter().filter(|c| c.guild_only).all(|c| {
        c.install_context
            .as_ref()
            .is_some_and(|i| i.as_ref() == [serenity::InstallationContext::Guild])
    }) {
        panic!(
            "some commands marked as `guild_only` do not have installation contexts restricted to `Guild`"
        );
    }

    if !commands.iter().filter(|c| c.guild_only).all(|c| {
        c.interaction_context
            .as_ref()
            .is_some_and(|i| i.as_ref() == [serenity::InteractionContext::Guild])
    }) {
        panic!(
            "some commands marked as `guild_only` do not have interaction contexts restricted to `Guild`"
        );
    }

    if !commands.iter().filter(|c| !c.guild_only).all(|c| {
        c.install_context.as_ref().is_some_and(|i| {
            i.as_ref()
                == [
                    serenity::InstallationContext::Guild,
                    serenity::InstallationContext::User,
                ]
        })
    }) {
        panic!(
            "some commands not marked as `guild_only` do not have unrestricted installation contexts"
        );
    }

    if !commands
        .iter()
        .filter(|c| !c.guild_only && !c.owners_only)
        .all(|c| {
            c.interaction_context.as_ref().is_some_and(|i| {
                i.as_ref()
                    == [
                        serenity::InteractionContext::Guild,
                        serenity::InteractionContext::BotDm,
                        serenity::InteractionContext::PrivateChannel,
                    ]
            })
        })
    {
        panic!(
            "some commands not marked as `guild_only` do not have unrestricted interaction contexts"
        );
    }

    if !commands
        .iter()
        .filter(|c| c.owners_only)
        .all(|c| c.default_member_permissions == serenity::Permissions::ADMINISTRATOR)
    {
        panic!(
            "some commands marked as `owners_only` do not have `default_member_permissions` set to ADMINISTRATOR"
        );
    }

    if !commands.iter().filter(|c| c.owners_only).all(|c| {
        c.install_context
            .as_ref()
            .is_some_and(|i| i.as_ref() == [serenity::InstallationContext::Guild])
    }) {
        panic!(
            "some commands marked as `owners_only` do not have install contexts restricted to `Guild`"
        );
    }

    if !commands.iter().filter(|c| c.owners_only).all(|c| {
        c.interaction_context
            .as_ref()
            .is_some_and(|i| i.as_ref() == [serenity::InteractionContext::Guild])
    }) {
        panic!(
            "some commands marked as `owners_only` do not have interaction contexts restricted to `Guild`"
        );
    }
}

pub struct EventHandler;

#[serenity::async_trait]
impl serenity::EventHandler for EventHandler {
    #[tracing::instrument(skip_all)]
    async fn dispatch(&self, ctx: &serenity::Context, event: &serenity::FullEvent) {
        use serenity::FullEvent;

        let outcome: eyre::Result<()> = async {
            match event {
                FullEvent::Ready { data_about_bot, .. } => {
                    use poise::builtins::{register_globally, register_in_guild};

                    tracing::info!(
                        user = data_about_bot.user.tag().as_ref(),
                        app = data_about_bot.application.id.get(),
                        "connected to Discord"
                    );

                    let commands_data = commands::all();
                    validate_commands(&commands_data);

                    let (count, global, guild, owners) = (
                        commands_data.len(),
                        commands_data
                            .iter()
                            .filter(|c| !c.owners_only && !c.guild_only)
                            .map(|c| c.name.to_string())
                            .collect::<Vec<_>>(),
                        commands_data
                            .iter()
                            .filter(|c| !c.owners_only && c.guild_only)
                            .map(|c| c.name.to_string())
                            .collect::<Vec<_>>(),
                        commands_data
                            .iter()
                            .filter(|c| c.owners_only)
                            .map(|c| c.name.to_string())
                            .collect::<Vec<_>>(),
                    );

                    let (public_commands, owner_commands) = commands_data
                        .into_iter()
                        .partition::<Vec<_>, _>(|c| !c.owners_only);

                    register_globally(&ctx.http, &public_commands).await?;

                    if let Some(guild) = CONFIG.admin_guild_id {
                        register_in_guild(&ctx.http, &owner_commands, guild).await?;
                    }

                    tracing::info!(
                        count,
                        ?global,
                        ?guild,
                        ?owners,
                        "registered application commands"
                    );

                    commands::restore::presence(ctx).await?;
                    commands::restore::reminders(ctx).await?;
                }

                FullEvent::InteractionCreate { interaction, .. } => {
                    if let Some(interaction) = interaction.as_message_component() {
                        handlers::config::handle(ctx, interaction).await?;
                    }
                }

                FullEvent::Message { new_message, .. } => {
                    if new_message.guild_id.is_some() {
                        Box::pin(handlers::message_guild(ctx, new_message)).await?;
                    } else {
                        handlers::message_dm(ctx, new_message).await?;
                    }
                }

                FullEvent::MessageUpdate { event, .. } => {
                    if let Some(guild_id) = event.message.guild_id
                        && let Some(storage) = &ctx.data::<crate::Data>().storage
                    {
                        let guild_config = storage.get_config(guild_id).await?;

                        let ids = handlers::log::LogMessageIds {
                            message: event.message.id,
                            channel: event.message.channel_id,
                            guild: guild_id,
                            author: event.message.author.id,
                        };

                        if !handlers::log::is_excluded(ctx, &guild_config, ids).await? {
                            let edited_timestamp = event
                                .message
                                .edited_timestamp
                                .map_or_else(jiff::Timestamp::now, |ts| *ts);

                            let prev_data = storage.get_message_log(event.message.id).await?;

                            let new_content = event.message.content.as_str();
                            let attachments = event.message.attachments.to_vec();

                            if let Some(prev) = &prev_data {
                                handlers::log::edit(
                                    ctx,
                                    &guild_config,
                                    ids,
                                    &prev.content,
                                    new_content,
                                    &attachments,
                                    &edited_timestamp,
                                )
                                .await?;
                            }

                            storage
                                .set_message_log(
                                    event.message.id,
                                    &MessageLog {
                                        content: new_content.to_owned(),
                                        author: event.message.author.id,
                                        attachments,
                                    },
                                )
                                .await?;
                        }
                    }

                    handlers::code_expansion::handle_edit(ctx, &event.message).await?;
                }

                FullEvent::MessageDelete {
                    channel_id,
                    deleted_message_id,
                    guild_id,
                    ..
                } => {
                    if let Some(guild_id) = guild_id
                        && let Some(storage) = &ctx.data::<crate::Data>().storage
                        && let Some(logged_data) =
                            storage.get_message_log(*deleted_message_id).await?
                    {
                        let guild_config = storage.get_config(*guild_id).await?;

                        let ids = handlers::log::LogMessageIds {
                            message: *deleted_message_id,
                            channel: *channel_id,
                            guild: *guild_id,
                            author: logged_data.author,
                        };

                        if !handlers::log::is_excluded(ctx, &guild_config, ids).await? {
                            handlers::log::delete(
                                ctx,
                                &guild_config,
                                ids,
                                &logged_data,
                                &jiff::Timestamp::now(),
                            )
                            .await?;
                        }

                        storage.del_message_log(*deleted_message_id).await?;
                    }

                    handlers::starboard::handle_deletion(
                        ctx,
                        *deleted_message_id,
                        *channel_id,
                        *guild_id,
                    )
                    .await?;

                    handlers::code_expansion::handle_delete(ctx, *channel_id, *deleted_message_id)
                        .await?;
                }

                FullEvent::MessageDeleteBulk {
                    channel_id,
                    multiple_deleted_messages_ids,
                    guild_id,
                    ..
                } => {
                    if let Some(guild_id) = guild_id
                        && let Some(storage) = &ctx.data::<crate::Data>().storage
                    {
                        let guild_config = storage.get_config(*guild_id).await?;

                        for deleted_message_id in multiple_deleted_messages_ids {
                            if let Some(logged_data) =
                                storage.get_message_log(*deleted_message_id).await?
                            {
                                let ids = handlers::log::LogMessageIds {
                                    message: *deleted_message_id,
                                    channel: *channel_id,
                                    guild: *guild_id,
                                    author: logged_data.author,
                                };

                                if !handlers::log::is_excluded(ctx, &guild_config, ids).await? {
                                    handlers::log::delete(
                                        ctx,
                                        &guild_config,
                                        ids,
                                        &logged_data,
                                        &jiff::Timestamp::now(),
                                    )
                                    .await?;
                                }

                                storage.del_message_log(*deleted_message_id).await?;
                            }
                        }
                    }
                }

                FullEvent::ReactionAdd { add_reaction, .. } => {
                    if add_reaction.guild_id.is_none() {
                        return Ok(());
                    }

                    handlers::starboard::handle(
                        ctx,
                        add_reaction.guild_id,
                        add_reaction.channel_id,
                        add_reaction.message_id,
                    )
                    .await?;
                }

                FullEvent::ReactionRemove {
                    removed_reaction, ..
                } => {
                    if removed_reaction.guild_id.is_none() {
                        return Ok(());
                    }

                    handlers::starboard::handle(
                        ctx,
                        removed_reaction.guild_id,
                        removed_reaction.channel_id,
                        removed_reaction.message_id,
                    )
                    .await?;
                }

                FullEvent::ReactionRemoveAll {
                    guild_id,
                    channel_id,
                    removed_from_message_id,
                    ..
                } => {
                    if guild_id.is_none() {
                        return Ok(());
                    }

                    handlers::starboard::handle(
                        ctx,
                        *guild_id,
                        *channel_id,
                        *removed_from_message_id,
                    )
                    .await?;
                }

                FullEvent::ReactionRemoveEmoji {
                    removed_reactions, ..
                } => {
                    if removed_reactions.guild_id.is_none() {
                        return Ok(());
                    }

                    handlers::starboard::handle(
                        ctx,
                        removed_reactions.guild_id,
                        removed_reactions.channel_id,
                        removed_reactions.message_id,
                    )
                    .await?;
                }

                FullEvent::GuildMemberAddition { new_member, .. } => {
                    handlers::log::member_join(ctx, new_member).await?;
                }

                FullEvent::GuildMemberRemoval {
                    user,
                    member_data_if_available,
                    guild_id,
                    ..
                } => {
                    handlers::log::member_leave(
                        ctx,
                        user,
                        member_data_if_available.as_ref(),
                        *guild_id,
                    )
                    .await?;
                }

                FullEvent::GuildAuditLogEntryCreate {
                    entry, guild_id, ..
                } => {
                    handlers::audit_log::handle(ctx, entry, *guild_id).await?;
                }

                FullEvent::GuildCreate { guild, .. } => {
                    if CONFIG
                        .allowed_guilds
                        .as_ref()
                        .is_some_and(|a| !a.contains(&guild.id()))
                    {
                        guild.id().leave(&ctx.http).await?;
                    }
                }

                &_ => {}
            }

            Ok(())
        }
        .await;

        if let Err(err) = outcome {
            tracing::error!("{err:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::commands;

    #[test]
    fn commands_are_valid() {
        super::validate_commands(&commands::all());
    }
}
