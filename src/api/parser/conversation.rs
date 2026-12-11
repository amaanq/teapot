#![expect(
   clippy::module_name_repetitions,
   reason = "the module is the namespace and the prefix names the domain"
)]
use super::tweet::parse_tweet_object;
use crate::{
   api::{
      schema::InstructionType,
      schema_responses::ConversationData,
   },
   error::{
      Error,
      Result,
   },
   types::{
      timeline::{
         Chain,
         Conversation,
         PaginatedResult,
      },
      tweet::Tweet,
   },
};

/// Parse a conversation from `TweetDetail` response.
pub fn parse_conversation(
   data: &ConversationData,
   tweet_id: &str,
   has_cursor: bool,
) -> Result<Conversation> {
   const MIN_REPLIES_FOR_CURSOR: usize = 20;

   if let Some(tweet_data) = data
      .tweet_result
      .as_ref()
      .and_then(|nested| nested.result.as_deref())
      && tweet_data.__typename.is_some()
   {
      let tweet = parse_tweet_object(tweet_data)?;
      return Ok(Conversation {
         tweet,
         replies_need_account: true,
         ..Default::default()
      });
   }

   let raw_instructions = data
      .threaded_conversation_with_injections_v2
      .as_ref()
      .map(|conv| conv.instructions.as_slice())
      .filter(|instr| !instr.is_empty())
      .ok_or_else(|| Error::TweetNotFound("No instructions array".to_owned()))?;

   let mut main_tweet = Option::<Tweet>::None;
   let mut before = Chain::default();
   let mut after = Chain::default();
   let mut replies = PaginatedResult::<Chain>::default();

   let target_id = tweet_id.parse().unwrap_or(0);

   for instruction in raw_instructions {
      if instruction.instruction_type != Some(InstructionType::TimelineAddEntries) {
         continue;
      }

      for entry in instruction.entries.as_deref().unwrap_or_default() {
         let entry_id = entry.entry_id_str();

         if entry_id.contains("promoted")
            || entry_id.starts_with("who-to-follow")
            || entry_id.starts_with("tweetdetailrelatedtweets")
            || entry_id.starts_with("label-")
         {
            continue;
         }
         if entry_id.starts_with("tweet-") {
            if let Some(tweet) = entry
               .tweet_result()
               .and_then(|result| parse_tweet_object(result).ok())
            {
               if tweet.id == target_id {
                  main_tweet = Some(tweet);
               } else {
                  before.content.push(tweet);
               }
            }
         } else if entry_id.starts_with("tombstone") {
            // Tombstone entry -- unavailable tweet in conversation
            let tombstone_id = entry_id
               .split('-')
               .next_back()
               .and_then(|id_str| id_str.parse().ok())
               .unwrap_or(0);
            let tweet = Tweet {
               id: tombstone_id,
               available: false,
               tombstone: "This tweet is unavailable".to_owned(),
               ..Default::default()
            };
            if tombstone_id == target_id {
               main_tweet = Some(tweet);
            } else {
               before.content.push(tweet);
            }
         } else if entry_id.starts_with("conversationthread-") {
            // Thread/replies -- check for self-thread (after) vs other replies
            let mut chain = Chain::default();
            let mut is_self_thread = false;

            for item in entry.items() {
               let item_id = item.entry_id_str();

               if item_id.contains("promoted") {
                  continue;
               }

               if item_id.contains("cursor-showmore") {
                  let cursor = item.cursor_value().unwrap_or_default();
                  chain.has_more = true;
                  chain.cursor = Some(cursor.to_owned());
                  continue;
               }

               if let Some(tweet_result) = item.tweet_result()
                  && let Ok(tweet) = parse_tweet_object(tweet_result)
               {
                  chain.content.push(tweet);
               }

               if item.display_type() == Some("SelfThread") {
                  is_self_thread = true;
               }
            }

            if !chain.content.is_empty() {
               if is_self_thread {
                  after = chain;
               } else {
                  replies.content.push(chain);
               }
            }
         } else if entry_id.starts_with("cursor-")
            && let Some(cursor_value) = entry.cursor_value()
         {
            if entry_id.contains("bottom") {
               replies.bottom = Some(cursor_value.to_owned());
            } else if entry_id.contains("top") {
               replies.top = Some(cursor_value.to_owned());
            }
         }
      }
   }

   // Twitter always sends a bottom_cursor even when there are no more
   // replies. The first page returns ~25 reply chains when there are more
   // pages. Subsequent pages return about 36. Strip dead cursors when the reply
   // count is well below the typical first-page size.
   if !has_cursor && replies.content.len() < MIN_REPLIES_FOR_CURSOR {
      replies.bottom = None;
   }

   // Paginated requests (with cursor) don't include the main tweet in the
   // response. Twitter only returns the next batch of replies.
   let tweet = if has_cursor {
      main_tweet.unwrap_or_default()
   } else {
      main_tweet
         .ok_or_else(|| Error::TweetNotFound("Main tweet not found in conversation".to_owned()))?
   };

   Ok(Conversation {
      tweet,
      before,
      after,
      replies,
      replies_need_account: false,
   })
}
