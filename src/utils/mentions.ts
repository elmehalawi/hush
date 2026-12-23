import {Channel, GroupMember, Mention, Message, resolveContactName} from '../store/signalStore';

const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/**
 * The name to show for someone in a group. Like Signal, everyone sees the name
 * they know the person by: their contact name, else the person's profile name,
 * else their number. That includes yourself, who is never "You" in a mention.
 */
export function memberName(
  uuid: string,
  userId: string | null,
  channels: Channel[],
  channelMessages: Message[],
  members: GroupMember[],
  fallback?: string,
): string {
  const member = members.find(m => m.uuid === uuid);
  const known = uuid === userId
    ? undefined
    : resolveContactName(uuid, userId, channels, channelMessages);
  const given = fallback && fallback !== 'Unknown' && !UUID_RE.test(fallback) ? fallback : undefined;
  return known || member?.name || given || member?.phoneNumber || 'Unknown';
}

/** Whether the text still reads "@Name" where the mention says it does. */
export function mentionMatches(text: string, m: Mention): boolean {
  return text.slice(m.start, m.start + m.length) === `@${m.name}`;
}

/**
 * Carry mentions over an edit to the text around them. A mention whose own
 * characters were edited is no longer one, and is left behind as plain text.
 */
export function shiftMentions(mentions: Mention[], before: string, after: string): Mention[] {
  if (mentions.length === 0 || before === after) return mentions;
  const delta = after.length - before.length;
  const shorter = Math.min(before.length, after.length);

  let prefix = 0;
  while (prefix < shorter && before[prefix] === after[prefix]) prefix++;
  let suffix = 0;
  while (suffix < shorter && before[before.length - 1 - suffix] === after[after.length - 1 - suffix]) suffix++;

  // Next to repeated characters it's ambiguous where the edit happened, so
  // keep a mention if it's untouched under either reading.
  return mentions.flatMap(m => {
    if (m.start + m.length <= prefix) return [m];
    if (m.start >= before.length - suffix) return [{...m, start: m.start + delta}];
    return [];
  });
}

/** Trim the text, keeping mentions in place. */
export function trimWithMentions(text: string, mentions: Mention[]): {text: string; mentions: Mention[]} {
  const leading = text.length - text.trimStart().length;
  const trimmed = text.trim();
  return {
    text: trimmed,
    mentions: mentions
      .map(m => ({...m, start: m.start - leading}))
      .filter(m => mentionMatches(trimmed, m)),
  };
}

export type MentionSegment = {type: 'text'; value: string} | {type: 'mention'; value: string};

/** Split text into plain runs and mentions, renaming each to its current name. */
export function splitMentions(text: string, mentions: Mention[], nameOf: (m: Mention) => string): MentionSegment[] {
  const segments: MentionSegment[] = [];
  let cursor = 0;
  for (const m of [...mentions].sort((a, b) => a.start - b.start)) {
    if (m.start < cursor || m.start + m.length > text.length) continue;
    if (m.start > cursor) segments.push({type: 'text', value: text.slice(cursor, m.start)});
    segments.push({type: 'mention', value: `@${nameOf(m)}`});
    cursor = m.start + m.length;
  }
  if (cursor < text.length) segments.push({type: 'text', value: text.slice(cursor)});
  return segments;
}
