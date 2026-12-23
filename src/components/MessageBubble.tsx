import React, {useState, useCallback, useRef, useEffect} from 'react';
import {View, Text, Image, StyleSheet, Dimensions, Pressable, Linking, NativeModules, useColorScheme, ActivityIndicator, Animated} from 'react-native';
import {Message, Attachment, GroupMember, Mention, Reaction, useSignalStore, resolveContactName, LOCAL_ID_PREFIX} from '../store/signalStore';
import {retrySend, discardSend} from '../hooks/useSignalClient';
import {AudioAttachmentView} from './AudioAttachmentView';
import {AlbumView, AlbumViewHandle} from './AlbumView';
import {SourceBadge} from './SourceBadge';
import {AttachmentThumbnail} from './AttachmentThumbnail';
import {CornerStyle, mediaCorners} from './bubbleCorners';
import {LinkPreviewCard} from './LinkPreviewCard';
import {AnimatedSwipeGestureView} from './NativeSwipeGestureView';
import {isImageType, isVideoType, isAudioType} from '../utils/attachmentIcon';
import {findSocialMediaUrl, socialMediaSource, useSocialMedia} from '../utils/socialMedia';
import {MentionSegment, memberName, splitMentions} from '../utils/mentions';
import {useColors} from '../theme/colors';

const {PresageModule} = NativeModules;

function openMediaPreview(filePath: string, group?: Attachment[]) {
  const paths = (group ?? []).map(a => a.filePath).filter((p): p is string => !!p);
  const index = paths.indexOf(filePath);
  if (paths.length > 1 && index >= 0) {
    PresageModule?.previewFiles(paths, index);
  } else {
    PresageModule?.previewFile(filePath);
  }
}

interface MessageBubbleProps {
  message: Message;
  isGroup?: boolean;
  isFirstInGroup?: boolean;
  isLastInGroup?: boolean;
  onReply?: (message: Message) => void;
  userId?: string | null;
  onRetryDownload?: (channelId: string, messageId: string, attachmentIndex: number) => void;
  showReadReceipt?: boolean;
  crossAlbumAttachments?: Attachment[];
}

const MAX_BUBBLE_WIDTH = Dimensions.get('window').width * 0.75;
const MAX_IMAGE_WIDTH = 280;
const MAX_IMAGE_HEIGHT = 360;
// A captioned image is widened to at least this so a tall, narrow photo
// doesn't squeeze its caption into a sliver.
const MIN_CAPTIONED_MEDIA_WIDTH = 220;

function getImageDimensions(attachment: Attachment) {
  const w = attachment.width || MAX_IMAGE_WIDTH;
  const h = attachment.height || MAX_IMAGE_WIDTH;
  const aspectRatio = w / h;

  let displayWidth = Math.min(w, MAX_IMAGE_WIDTH);
  let displayHeight = displayWidth / aspectRatio;

  if (displayHeight > MAX_IMAGE_HEIGHT) {
    displayHeight = MAX_IMAGE_HEIGHT;
    displayWidth = displayHeight * aspectRatio;
  }

  return {width: displayWidth, height: displayHeight};
}

// Dimensions when the media must span a fixed width (so it lines up with its
// caption). Keeps the aspect ratio up to MAX_IMAGE_HEIGHT, then crops.
function getFilledDimensions(attachment: Attachment, width: number) {
  const natural = getImageDimensions(attachment);
  const height = Math.min(natural.height * (width / natural.width), MAX_IMAGE_HEIGHT);
  return {width, height};
}

// Stands in for an Instagram/TikTok/Pinterest post while it downloads. Sized
// like the portrait video it most often turns out to be, so the message usually
// doesn't jump when the real media replaces it.
const SOCIAL_MEDIA_PLACEHOLDER: Attachment = {contentType: 'video/mp4', width: 1080, height: 1920};

const URL_REGEX = /(https?:\/\/[^\s<>"{}|\\^`\[\]]+)/g;

const EMPTY_MESSAGES: Message[] = [];

const EMPTY_MEMBERS: GroupMember[] = [];

/** Resolves mentions to the current name for each person. */
function useMentionNames(channelId?: string): (m: Mention) => string {
  const channels = useSignalStore(s => s.channels);
  const userId = useSignalStore(s => s.userId);
  const channelMessages = useSignalStore(s => channelId ? s.messages[channelId] : undefined) || EMPTY_MESSAGES;
  const members = useSignalStore(s => channelId ? s.groupMembers[channelId] : undefined) || EMPTY_MEMBERS;
  return m => memberName(m.uuid, userId, channels, channelMessages, members, m.name);
}

function LinkifiedText({text, isOutgoing, mentions, channelId}: {text: string; isOutgoing: boolean; mentions?: Mention[]; channelId?: string}) {
  const c = useColors();
  const isDark = useColorScheme() === 'dark';
  const nameOf = useMentionNames(channelId);

  type Segment = MentionSegment | {type: 'url'; value: string};
  const segments = splitMentions(text, mentions || [], nameOf);

  // Now split text segments by URLs
  const finalSegments: Segment[] = [];
  for (const seg of segments) {
    if (seg.type !== 'text') {
      finalSegments.push(seg);
      continue;
    }
    const urlParts = seg.value.split(URL_REGEX);
    for (const part of urlParts) {
      if (URL_REGEX.test(part)) {
        finalSegments.push({type: 'url', value: part});
      } else if (part) {
        finalSegments.push({type: 'text', value: part});
      }
    }
  }

  if (finalSegments.length === 1 && finalSegments[0].type === 'text') {
    return (
      <Text selectable style={[styles.body, styles.bodySelectable, {color: c.incomingBody}, isOutgoing && styles.bodyOutgoing]}>
        {text}
      </Text>
    );
  }

  return (
    <Text selectable style={[styles.body, styles.bodySelectable, {color: c.incomingBody}, isOutgoing && styles.bodyOutgoing]}>
      {finalSegments.map((seg, i) => {
        if (seg.type === 'url') {
          return (
            <Text key={i} style={styles.link} onPress={(e: any) => {
              // Only open URL on left-click; let right-clicks propagate to the
              // bubble's context-menu handler instead of swallowing the event.
              if (e.nativeEvent?.button === 2) return;
              Linking.openURL(seg.value);
            }}>
              {seg.value}
            </Text>
          );
        }
        if (seg.type === 'mention') {
          return (
            <Text key={i} style={[styles.mentionText, isDark && styles.mentionTextDark, isOutgoing && styles.mentionTextOutgoing]}>
              {seg.value}
            </Text>
          );
        }
        return seg.value;
      })}
    </Text>
  );
}

function AttachmentView({
  attachment,
  isOutgoing,
  onRetry,
  onRightClick,
  fillWidth,
  corners,
  pending,
  source,
}: {
  attachment: Attachment;
  isOutgoing: boolean;
  onRetry?: () => void;
  onRightClick?: (e: any, attachment: Attachment) => void;
  fillWidth?: number;
  corners?: CornerStyle;
  // Still being fetched by us rather than by Signal, so keep the spinner up
  // (no retry timeout) in a box the size of the media to come.
  pending?: boolean;
  // Where media fetched from a link came from, shown as a small label.
  source?: string;
}) {
  const c = useColors();
  const [showRetry, setShowRetry] = useState(false);

  // Show retry button after 15s if still no filePath
  useEffect(() => {
    if (attachment.filePath) {
      setShowRetry(false);
      return;
    }
    const timer = setTimeout(() => setShowRetry(true), 15000);
    return () => clearTimeout(timer);
  }, [attachment.filePath]);

  if (!attachment.filePath) {
    const pendingDims = pending
      ? fillWidth ? getFilledDimensions(attachment, fillWidth) : getImageDimensions(attachment)
      : undefined;
    return (
      <View style={[styles.failedAttachment, pendingDims, corners]}>
        {showRetry && !pending ? (
          <>
            <Text style={styles.failedAttachmentText}>Download failed</Text>
            {onRetry && (
              <Pressable onPress={onRetry} style={styles.retryButton}>
                <Text style={styles.retryButtonText}>Retry</Text>
              </Pressable>
            )}
          </>
        ) : (
          <>
            <ActivityIndicator size="small" color="#999" />
            <Text style={[styles.failedAttachmentText, {marginTop: 4}]}>Downloading...</Text>
          </>
        )}
      </View>
    );
  }

  const handlePressIn = (e: any) => {
    if (e.nativeEvent?.button === 2) {
      onRightClick?.(e, attachment);
      return;
    }
    openMediaPreview(attachment.filePath!);
  };

  if (isImageType(attachment.contentType)) {
    const dims = fillWidth ? getFilledDimensions(attachment, fillWidth) : getImageDimensions(attachment);
    return (
      <Pressable onPressIn={handlePressIn}>
        <Image
          source={{uri: `file://${attachment.filePath}`}}
          style={[styles.attachmentImage, corners, {width: dims.width, height: dims.height}]}
          resizeMode="cover"
        />
        {source && <SourceBadge source={source} />}
      </Pressable>
    );
  }

  if (isVideoType(attachment.contentType)) {
    const dims = fillWidth ? getFilledDimensions(attachment, fillWidth) : getImageDimensions(attachment);
    const thumbUri = attachment.thumbnailPath
      ? `file://${attachment.thumbnailPath}`
      : undefined;
    return (
      <Pressable onPressIn={handlePressIn}>
        <View style={[styles.videoContainer, corners, {width: dims.width, height: dims.height}]}>
          {thumbUri ? (
            <Image
              source={{uri: thumbUri}}
              style={[styles.attachmentImage, corners, {width: dims.width, height: dims.height}]}
              resizeMode="cover"
            />
          ) : (
            <View style={[styles.videoPlaceholder, corners, {width: dims.width, height: dims.height}]} />
          )}
          <View style={styles.playButtonOverlay}>
            <View style={styles.playButton}>
              <Text style={styles.playIcon}>{'\u25B6'}</Text>
            </View>
          </View>
          {source && <SourceBadge source={source} />}
        </View>
      </Pressable>
    );
  }

  // Generic file attachment — render the native OS file-type icon (shared with
  // the compose-bar attachment strip via AttachmentThumbnail).
  return (
    <Pressable onPressIn={handlePressIn}>
      <View style={[styles.fileAttachment, isOutgoing && styles.fileAttachmentOutgoing]}>
        <AttachmentThumbnail
          size={40}
          contentType={attachment.contentType}
          filePath={attachment.filePath}
          thumbnailPath={attachment.thumbnailPath}
          background={false}
          borderRadius={6}
          style={styles.fileIcon}
        />
        <Text
          style={[styles.fileName, {color: c.incomingBody}, isOutgoing && styles.fileNameOutgoing]}
          numberOfLines={2}>
          {attachment.fileName || 'File'}
        </Text>
      </View>
    </Pressable>
  );
}

function ReactionsRow({
  reactions,
  isOutgoing,
}: {
  reactions: Reaction[];
  isOutgoing: boolean;
}) {
  const colorScheme = useColorScheme();

  // Group reactions by emoji and count them
  const grouped = new Map<string, number>();
  for (const r of reactions) {
    grouped.set(r.emoji, (grouped.get(r.emoji) || 0) + 1);
  }

  if (reactions.length === 0) return null;

  const pillBg = colorScheme === 'dark' ? 'rgba(255, 255, 255, 0.12)' : 'rgba(0, 0, 0, 0.06)';
  const pillBorder = colorScheme === 'dark' ? 'rgba(255, 255, 255, 0.15)' : 'rgba(0, 0, 0, 0.1)';
  const countColor = colorScheme === 'dark' ? '#aaa' : '#666';

  return (
    <View style={[styles.reactionsContainer, isOutgoing ? styles.reactionsOutgoing : styles.reactionsIncoming]}>
      {Array.from(grouped.entries()).map(([emoji, count]) => (
        <View key={emoji} style={[styles.reactionPill, {backgroundColor: pillBg, borderColor: pillBorder}]}>
          <Text style={styles.reactionEmoji}>{emoji}</Text>
          {count > 1 && <Text style={[styles.reactionCount, {color: countColor}]}>{count}</Text>}
        </View>
      ))}
    </View>
  );
}

function DoubleCheckIcon({color}: {color: string}) {
  return (
    <View style={{flexDirection: 'row', alignItems: 'center'}}>
      <Text style={{fontSize: 12, color}}>{'\u2713'}</Text>
      <Text style={{fontSize: 12, color, marginLeft: -4}}>{'\u2713'}</Text>
    </View>
  );
}

function QuoteBanner({quote, isOutgoing, channelId}: {quote: Message['quote']; isOutgoing: boolean; channelId?: string}) {
  const c = useColors();
  const colorScheme = useColorScheme();
  const channels = useSignalStore(s => s.channels);
  const userId = useSignalStore(s => s.userId);
  const channelMessages = useSignalStore(s => channelId ? s.messages[channelId] : undefined) || EMPTY_MESSAGES;
  const nameOf = useMentionNames(channelId);
  if (!quote) return null;

  const authorDisplayName = resolveContactName(quote.authorId, userId, channels, channelMessages)
    || quote.authorName
    || quote.authorId;

  const barColor = isOutgoing ? 'rgba(255, 255, 255, 0.5)' : '#2196f3';
  const bgColor = isOutgoing
    ? 'rgba(255, 255, 255, 0.12)'
    : colorScheme === 'dark' ? 'rgba(255, 255, 255, 0.08)' : 'rgba(0, 0, 0, 0.05)';
  const nameColor = isOutgoing ? 'rgba(255, 255, 255, 0.9)' : '#2196f3';
  const textColor = isOutgoing ? 'rgba(255, 255, 255, 0.7)' : c.secondaryLabel;

  return (
    <View style={[quoteBannerStyles.container, {backgroundColor: bgColor}]}>
      <View style={[quoteBannerStyles.bar, {backgroundColor: barColor}]} />
      <View style={quoteBannerStyles.content}>
        <Text style={[quoteBannerStyles.authorName, {color: nameColor}]} numberOfLines={1}>
          {authorDisplayName}
        </Text>
        {quote.text ? (
          <Text style={[quoteBannerStyles.text, {color: textColor}]} numberOfLines={2}>
            {splitMentions(quote.text, quote.mentions || [], nameOf).map(s => s.value).join('')}
          </Text>
        ) : null}
      </View>
    </View>
  );
}

const quoteBannerStyles = StyleSheet.create({
  container: {
    borderRadius: 6,
    marginHorizontal: 4,
    marginTop: 4,
    marginBottom: 2,
    overflow: 'hidden',
  },
  bar: {
    position: 'absolute',
    top: 0,
    bottom: 0,
    left: 0,
    width: 3,
  },
  content: {
    paddingVertical: 4,
    paddingLeft: 11,
    paddingRight: 8,
  },
  authorName: {
    fontSize: 12,
    fontWeight: '600',
  },
  text: {
    fontSize: 12,
    marginTop: 1,
  },
});

const SWIPE_THRESHOLD = 60;

export function MessageBubble({message, isGroup, isFirstInGroup = true, isLastInGroup = true, onReply, userId, onRetryDownload, showReadReceipt, crossAlbumAttachments}: MessageBubbleProps) {
  const colorScheme = useColorScheme();
  const c = useColors();
  const incomingBubbleBg = colorScheme === 'dark' ? '#3A3A3D' : '#E9E9EB';
  const outgoingBubbleBg = colorScheme === 'dark' ? '#2E6FA3' : '#3A9DF5';
  const isOutgoing = message.isOutgoing;
  const showSenderInfo = !!isGroup && !isOutgoing;
  const showSenderName = showSenderInfo && isFirstInGroup;
  const showAvatar = showSenderInfo && isLastInGroup;
  // Swipe-to-reply gesture (driven by native trackpad scroll events)
  const swipeAnim = useRef(new Animated.Value(0)).current;
  const swipeTriggered = useRef(false);
  const swipeEnded = useRef(false);
  const albumRef = useRef<AlbumViewHandle>(null);

  const handleSwipeUpdate = useCallback((e: any) => {
    if (swipeEnded.current) { return; }
    const deltaX = e.nativeEvent.deltaX;
    if (deltaX > 0) {
      // Right swipe: apply with diminishing returns
      swipeAnim.setValue(Math.min(deltaX * 0.5, 50));
      if (deltaX > SWIPE_THRESHOLD && !swipeTriggered.current) {
        swipeTriggered.current = true;
      }
    } else {
      swipeAnim.setValue(0);
    }
  }, [swipeAnim]);

  const handleSwipeEnd = useCallback(() => {
    swipeEnded.current = true;
    if (swipeTriggered.current && onReply) {
      onReply(message);
    }
    swipeTriggered.current = false;
    Animated.spring(swipeAnim, {
      toValue: 0,
      useNativeDriver: false,
      tension: 100,
      friction: 10,
    }).start(() => {
      swipeEnded.current = false;
    });
  }, [swipeAnim, onReply, message]);

  // Album swipe handlers — forward events from the outer gesture view to AlbumView
  const handleAlbumSwipeUpdate = useCallback((e: any) => {
    albumRef.current?.onSwipeUpdate(e.nativeEvent.deltaX);
  }, []);

  const handleAlbumSwipeEnd = useCallback((e: any) => {
    albumRef.current?.onSwipeEnd(e?.nativeEvent?.deltaX ?? 0);
  }, []);

  // Find current user's existing reaction emoji on this message
  const myReaction = userId
    ? message.reactions.find(r => r.senderId === userId)
    : undefined;

  // Look up sender's avatar from their DM channel
  const senderChannel = useSignalStore(state =>
    showSenderInfo ? state.channels.find(c => c.id === message.senderId) : undefined,
  );
  const senderAvatar = senderChannel?.avatarPath;
  const senderInitial = message.senderName?.charAt(0).toUpperCase() || '?';

  // An Instagram/TikTok/Pinterest link is shown as the media in the post it
  // points to, as though it had been sent as attachments, so a multi-item post
  // becomes an album. The link itself goes when it was the whole message, and
  // the link preview goes either way. If the media can't be fetched the message
  // falls back to rendering as plain text.
  const socialUrl = message.attachments.length === 0 ? findSocialMediaUrl(message.body) : null;
  const socialMedia = useSocialMedia(socialUrl);
  const showSocialMedia = !!socialMedia && socialMedia.status !== 'failed';
  const socialSource = showSocialMedia && socialUrl ? socialMediaSource(socialUrl) : undefined;
  const attachments = showSocialMedia
    ? socialMedia.status === 'ready' ? socialMedia.attachments : [SOCIAL_MEDIA_PLACEHOLDER]
    : message.attachments;
  const body = showSocialMedia && message.body?.trim() === socialUrl ? undefined : message.body;
  const linkPreviews = showSocialMedia ? [] : message.linkPreviews;

  const audioAttachments = attachments.filter(a => isAudioType(a.contentType));
  const nonAudioAttachments = attachments.filter(a => !isAudioType(a.contentType));
  const hasAttachments = nonAudioAttachments.length > 0;
  const hasAudio = audioAttachments.length > 0;
  const hasBody = !!body;
  const mediaAttachments = crossAlbumAttachments || nonAudioAttachments.filter(
    a => isImageType(a.contentType) || isVideoType(a.contentType),
  );
  const hasMedia = mediaAttachments.length > 0;
  const audioOnly = hasAudio && !hasBody && !hasAttachments;
  const isAlbum = mediaAttachments.length > 1;
  const isSingleMediaOnly = mediaAttachments.length === 1 && !hasBody && nonAudioAttachments.length === 1;

  // Compute border radius based on position within message group.
  // Only the tail side changes: right for outgoing, left for incoming.
  // The tail corner (bottom-right outgoing, bottom-left incoming) always stays small.
  // Non-first messages get a small radius on the top corner of the tail side.
  const groupRadiusStyle = isFirstInGroup
    ? undefined
    : isOutgoing
      ? {borderTopRightRadius: 4}
      : {borderTopLeftRadius: 4};

  const allMedia = crossAlbumAttachments ? true : hasMedia && nonAudioAttachments.length === mediaAttachments.length;
  // Any message with media attachments renders bubble-free; text gets its own caption bubble
  const useBubbleMediaOnly = allMedia && !message.quote;

  // With a caption, the media and caption share one width: without this the
  // caption grows the column past the fixed-width image, which is left
  // stranded at one edge.
  let captionedMediaWidth: number | undefined;
  if (hasBody && allMedia) {
    if (isAlbum) {
      captionedMediaWidth = Math.max(...mediaAttachments.map(a => getImageDimensions(a).width));
    } else {
      const single = mediaAttachments[0];
      const naturalWidth = single.filePath ? getImageDimensions(single).width : MAX_IMAGE_WIDTH;
      captionedMediaWidth = Math.min(MAX_IMAGE_WIDTH, Math.max(naturalWidth, MIN_CAPTIONED_MEDIA_WIDTH));
    }
  }
  // Media sits in the sender's run of bubbles, so its spine-side corners
  // (right for outgoing, left for incoming) stay tight like a text bubble's.
  // Inside a quote bubble the bubble itself carries the spine, so the media
  // only needs to follow its 3pt inset.
  const corners = !hasMedia
    ? undefined
    : useBubbleMediaOnly
      ? mediaCorners(isOutgoing, isFirstInGroup ? 17 : 4, 4, 17)
      : mediaCorners(isOutgoing, 2, 2, 15);
  const captionCorners = isOutgoing ? {borderTopRightRadius: 4} : {borderTopLeftRadius: 4};

  const bubbleStyle = useBubbleMediaOnly
    ? [
        styles.bubbleMediaOnly,
        showSenderInfo && styles.bubbleInGroup,
        captionedMediaWidth !== undefined && {width: captionedMediaWidth},
      ]
    : [
        styles.bubble,
        isOutgoing ? [styles.bubbleOutgoing, {backgroundColor: outgoingBubbleBg}] : [styles.bubbleIncoming, {backgroundColor: incomingBubbleBg}],
        hasMedia && styles.bubbleWithMedia,
        showSenderInfo && styles.bubbleInGroup,
        groupRadiusStyle,
        // + bubbleWithMedia's padding on both sides
        captionedMediaWidth !== undefined && {width: captionedMediaWidth + 6},
      ];

  const readReceiptColor = colorScheme === 'dark' ? 'rgba(255,255,255,0.4)' : '#8E8E93';

  // Resolve read-by names for group chats
  const channels = useSignalStore(state => state.channels);
  const readReceiptLabel = (() => {
    if (!showReadReceipt || !isGroup || message.readBy.length === 0) {
      return 'Read';
    }
    const names = message.readBy
      .map(uuid => channels.find(ch => ch.id === uuid)?.name)
      .filter(Boolean);
    if (names.length === 0) {
      return 'Read';
    }
    return `Read by ${names.join(', ')}`;
  })();

  // Not yet accepted by the server: still sending, or failed and retryable
  const isUnsent = message.id.startsWith(LOCAL_ID_PREFIX);
  const unsentStyle = isUnsent && styles.bubbleUnsent;

  const statusBelow = isOutgoing ? (
    <>
      {message.status === 'sending' && (
        <View style={[styles.belowBubbleStatus, styles.belowBubbleStatusOutgoing, styles.statusRow]}>
          <ActivityIndicator size="small" color="#8E8E93" style={styles.sendingSpinner} />
          <Text style={styles.sendingText}>Sending…</Text>
        </View>
      )}
      {message.status === 'failed' && (
        <View style={[styles.belowBubbleStatus, styles.belowBubbleStatusOutgoing, styles.statusRow]}>
          <Text style={styles.failedText}>{'\u26A0'} Not sent</Text>
          {isUnsent && (
            <>
              <Text style={styles.failedText}>{' · '}</Text>
              <Pressable onPress={() => retrySend(message.channelId, message.id)}>
                <Text style={[styles.failedText, styles.failedAction]}>Retry</Text>
              </Pressable>
              <Text style={styles.failedText}>{' · '}</Text>
              <Pressable onPress={() => discardSend(message.channelId, message.id)}>
                <Text style={[styles.failedText, styles.failedAction]}>Delete</Text>
              </Pressable>
            </>
          )}
        </View>
      )}
      {showReadReceipt && (
        <View style={[styles.belowBubbleStatus, styles.belowBubbleStatusOutgoing]}>
          <Text style={[styles.readText, {color: readReceiptColor}]}>{readReceiptLabel}</Text>
        </View>
      )}
    </>
  ) : null;

  // First downloaded attachment for context menu file actions (any type, not
  // just media — so PDFs, docx, etc. also get Save/Open items). Prefer media,
  // then fall back to any non-audio file that has been downloaded.
  const firstFileAttachment =
    mediaAttachments.find(a => a.filePath) ||
    nonAudioAttachments.find(a => a.filePath) ||
    null;

  const handleBubblePressIn = useCallback((e: any, target?: Attachment) => {
    // Reply/react need the server's timestamp, which an unsent message lacks
    if (e.nativeEvent?.button === 2 && !isUnsent) {
      const authorName = message.isOutgoing
        ? 'You'
        : message.senderName || message.senderId;
      // Save/Open should act on the attachment actually right-clicked; only
      // fall back to the message's first file when the click was on the bubble.
      const fileAttachment = target?.filePath ? target : firstFileAttachment;
      PresageModule?.showMessageContextMenu(
        message.body || '',
        message.mentions,
        message.timestamp,
        message.senderId,
        authorName,
        message.channelId,
        myReaction?.emoji || '',
        fileAttachment?.filePath || '',
        fileAttachment?.fileName || '',
      );
    }
  }, [isUnsent, message.body, message.mentions, message.timestamp, message.senderId, message.senderName, message.isOutgoing, message.channelId, myReaction?.emoji, firstFileAttachment?.filePath, firstFileAttachment?.fileName]);

  const audioContent = hasAudio ? (
    <View>
      {audioAttachments.filter(a => a.filePath).map((attachment, index) => (
        <AudioAttachmentView
          key={`audio-${index}`}
          filePath={attachment.filePath!}
          isOutgoing={isOutgoing}
          isFirstInGroup={isFirstInGroup}
          onRightClick={(e) => handleBubblePressIn(e, attachment)}
        />
      ))}
    </View>
  ) : null;

  const bubbleContent = (
    <>
      {message.quote && <QuoteBanner quote={message.quote} isOutgoing={isOutgoing} channelId={message.channelId} />}
      {hasAttachments && !isAlbum && (
        <View style={[styles.attachmentsContainer, corners]}>
          {nonAudioAttachments.map((attachment, index) => (
            <AttachmentView
              key={index}
              attachment={attachment}
              isOutgoing={isOutgoing}
              onRetry={
                onRetryDownload && !attachment.filePath && !showSocialMedia
                  ? () => onRetryDownload(message.channelId, message.id, message.attachments.indexOf(attachment))
                  : undefined
              }
              onRightClick={handleBubblePressIn}
              fillWidth={captionedMediaWidth}
              corners={corners}
              pending={showSocialMedia}
              source={socialSource}
            />
          ))}
        </View>
      )}
      {isAlbum && (
        <AlbumView
          ref={albumRef}
          attachments={mediaAttachments}
          isOutgoing={isOutgoing}
          corners={corners}
          onPreview={(filePath) => openMediaPreview(filePath, mediaAttachments)}
          onRightClick={handleBubblePressIn}
          source={socialSource}
        />
      )}
      {hasBody && hasMedia && (
        <View style={[
          styles.captionBubble,
          isOutgoing
            ? [styles.bubbleOutgoing, {backgroundColor: outgoingBubbleBg}]
            : [styles.bubbleIncoming, {backgroundColor: incomingBubbleBg}],
          captionCorners,
        ]}>
          <LinkifiedText text={body!} isOutgoing={isOutgoing} mentions={message.mentions} channelId={message.channelId} />
        </View>
      )}
      {hasBody && !hasMedia && (
        <LinkifiedText text={body!} isOutgoing={isOutgoing} mentions={message.mentions} channelId={message.channelId} />
      )}
      {linkPreviews.length > 0 && (
        <View style={styles.linkPreviewContainer}>
          <LinkPreviewCard
            url={linkPreviews[0].url}
            title={linkPreviews[0].title}
            description={linkPreviews[0].description}
            image={linkPreviews[0].image}
            onPress={() => Linking.openURL(linkPreviews[0].url)}
            isOutgoing={isOutgoing}
          />
        </View>
      )}
      {!hasBody && !hasAttachments && !hasAudio && linkPreviews.length === 0 && (
        <Text style={[styles.body, {color: c.incomingBody}, isOutgoing && styles.bodyOutgoing]}>
          [No content]
        </Text>
      )}
      {message.edited && (
        <Text style={[styles.editedLabel, {color: c.incomingBody}, isOutgoing && styles.bodyOutgoing]}>
          edited
        </Text>
      )}
    </>
  );

  const hasReactions = message.reactions.length > 0;

  const reactionsRow = (
    <ReactionsRow
      reactions={message.reactions}
      isOutgoing={isOutgoing}
    />
  );

  return (
    <AnimatedSwipeGestureView
      onSwipeUpdate={isAlbum ? handleAlbumSwipeUpdate : (onReply ? handleSwipeUpdate : undefined)}
      onSwipeEnd={isAlbum ? handleAlbumSwipeEnd : (onReply ? handleSwipeEnd : undefined)}
      style={[
        styles.container,
        isOutgoing ? styles.outgoing : styles.incoming,
        hasReactions && styles.containerWithReactions,
        !isAlbum && {transform: [{translateX: swipeAnim}]},
      ]}>
      {showSenderInfo ? (
        <View style={styles.groupRow}>
          {showAvatar ? (
            <View style={styles.senderAvatarContainer}>
              {senderAvatar ? (
                <Image
                  source={{uri: `file://${senderAvatar}`}}
                  style={styles.senderAvatarImage}
                />
              ) : (
                <View style={styles.senderAvatarFallback}>
                  <Text style={styles.senderAvatarText}>{senderInitial}</Text>
                </View>
              )}
            </View>
          ) : (
            <View style={styles.senderAvatarSpacer} />
          )}
          <View style={styles.groupBubbleColumn}>
            {showSenderName && message.senderName && (
              <Text style={styles.senderName}>{message.senderName}</Text>
            )}
            {audioContent}
            {!audioOnly && <Pressable onPressIn={handleBubblePressIn}><View style={[bubbleStyle, unsentStyle]}>{bubbleContent}</View></Pressable>}
            {reactionsRow}
            {statusBelow}
          </View>
        </View>
      ) : (
        <>
          {audioContent}
          {!audioOnly && <Pressable onPressIn={handleBubblePressIn}><View style={[bubbleStyle, unsentStyle]}>{bubbleContent}</View></Pressable>}
          {reactionsRow}
          {statusBelow}
        </>
      )}
    </AnimatedSwipeGestureView>
  );
}

const styles = StyleSheet.create({
  container: {
    marginVertical: 2,
    marginHorizontal: 8,
  },
  containerWithReactions: {
    marginBottom: 4,
  },
  outgoing: {
    alignItems: 'flex-end',
  },
  incoming: {
    alignItems: 'flex-start',
  },
  groupRow: {
    flexDirection: 'row',
    alignItems: 'flex-end',
    maxWidth: '80%',
  },
  senderAvatarContainer: {
    width: 28,
    height: 28,
    borderRadius: 14,
    marginRight: 6,
    marginBottom: 2,
    overflow: 'hidden',
  },
  senderAvatarImage: {
    width: 28,
    height: 28,
    borderRadius: 14,
  },
  senderAvatarFallback: {
    width: 28,
    height: 28,
    borderRadius: 14,
    backgroundColor: '#7B8794',
    alignItems: 'center',
    justifyContent: 'center',
  },
  senderAvatarText: {
    color: 'white',
    fontSize: 12,
    fontWeight: '600',
  },
  senderAvatarSpacer: {
    width: 28,
    marginRight: 6,
  },
  groupBubbleColumn: {
    flexShrink: 1,
  },
  senderName: {
    fontSize: 12,
    color: '#2196f3',
    fontWeight: '500',
    marginBottom: 2,
    marginLeft: 4,
  },
  bubble: {
    maxWidth: '75%',
    paddingVertical: 6,
    paddingHorizontal: 10,
    borderRadius: 18,
  },
  bubbleOutgoing: {
    backgroundColor: '#2196f3',
    borderBottomRightRadius: 4,
  },
  bubbleIncoming: {
    borderBottomLeftRadius: 4,
  },
  bubbleInGroup: {
    maxWidth: undefined,
  },
  bubbleWithMedia: {
    padding: 3,
    overflow: 'hidden',
  },
  bubbleMediaOnly: {
    maxWidth: '75%',
    backgroundColor: 'transparent',
  },
  attachmentsContainer: {
    borderRadius: 17,
    overflow: 'hidden',
  },
  attachmentImage: {
    borderRadius: 17,
    overflow: 'hidden',
  },
  videoContainer: {
    borderRadius: 17,
    overflow: 'hidden',
  },
  playButtonOverlay: {
    ...StyleSheet.absoluteFillObject,
    alignItems: 'center',
    justifyContent: 'center',
  },
  playButton: {
    width: 44,
    height: 44,
    borderRadius: 22,
    backgroundColor: 'rgba(0, 0, 0, 0.5)',
    alignItems: 'center',
    justifyContent: 'center',
  },
  playIcon: {
    color: 'white',
    fontSize: 18,
    marginLeft: 3,
  },
  videoPlaceholder: {
    borderRadius: 17,
    backgroundColor: 'rgba(0, 0, 0, 0.15)',
  },
  failedAttachment: {
    width: MAX_IMAGE_WIDTH,
    height: 80,
    borderRadius: 17,
    backgroundColor: 'rgba(0, 0, 0, 0.1)',
    alignItems: 'center',
    justifyContent: 'center',
  },
  failedAttachmentText: {
    fontSize: 12,
    color: '#999',
  },
  retryButton: {
    marginTop: 6,
    paddingHorizontal: 12,
    paddingVertical: 4,
    borderRadius: 12,
    backgroundColor: 'rgba(0, 0, 0, 0.15)',
  },
  retryButtonText: {
    fontSize: 12,
    color: '#2196f3',
    fontWeight: '500',
  },
  belowBubbleStatus: {
    marginTop: 2,
    paddingHorizontal: 4,
  },
  belowBubbleStatusOutgoing: {
    alignItems: 'flex-end',
  },
  statusRow: {
    flexDirection: 'row',
    alignItems: 'center',
    justifyContent: 'flex-end',
  },
  bubbleUnsent: {
    opacity: 0.55,
  },
  sendingSpinner: {
    transform: [{scale: 0.6}],
    width: 14,
    height: 14,
    marginRight: 3,
  },
  sendingText: {
    fontSize: 11,
    color: '#8E8E93',
  },
  failedText: {
    fontSize: 11,
    color: '#FF3B30',
  },
  failedAction: {
    fontWeight: '600',
  },
  readText: {
    fontSize: 10,
    fontWeight: '600',
  },
  fileAttachment: {
    flexDirection: 'row',
    alignItems: 'center',
    padding: 10,
    borderRadius: 12,
    backgroundColor: 'rgba(0, 0, 0, 0.05)',
    margin: 4,
    minWidth: 200,
  },
  fileAttachmentOutgoing: {
    backgroundColor: 'rgba(255, 255, 255, 0.15)',
  },
  fileIcon: {
    marginRight: 10,
  },
  fileName: {
    fontSize: 13,
    flex: 1,
  },
  fileNameOutgoing: {
    color: 'white',
  },
  captionBubble: {
    marginTop: 3,
    paddingHorizontal: 10,
    paddingVertical: 6,
    borderRadius: 18,
  },
  linkPreviewContainer: {
    marginTop: 4,
    marginHorizontal: 3,
    marginBottom: 2,
  },
  body: {
    fontSize: 13,
  },
  // Reaches out over the bubble's padding, so that a selection can be started
  // from just beside the text and not only right on it.
  bodySelectable: {
    marginHorizontal: -10,
    paddingHorizontal: 10,
    marginVertical: -6,
    paddingVertical: 6,
  },
  bodyOutgoing: {
    color: 'white',
  },
  editedLabel: {
    fontSize: 10,
    opacity: 0.6,
    marginTop: 2,
    alignSelf: 'flex-end',
  },
  link: {
    textDecorationLine: 'underline',
  },
  mentionText: {
    fontWeight: '600',
    color: '#0A6CD6',
    backgroundColor: 'rgba(10, 108, 214, 0.12)',
  },
  mentionTextDark: {
    color: '#7CB8F0',
    backgroundColor: 'rgba(124, 184, 240, 0.18)',
  },
  mentionTextOutgoing: {
    color: '#FFFFFF',
    backgroundColor: 'rgba(255, 255, 255, 0.22)',
  },
  reactionsContainer: {
    flexDirection: 'row',
    flexWrap: 'wrap',
    alignItems: 'center',
    marginTop: -8,
    gap: 4,
  },
  reactionsOutgoing: {
    justifyContent: 'flex-end',
    paddingRight: 4,
  },
  reactionsIncoming: {
    justifyContent: 'flex-start',
    paddingLeft: 4,
  },
  reactionPill: {
    flexDirection: 'row',
    alignItems: 'center',
    borderRadius: 12,
    paddingHorizontal: 6,
    paddingVertical: 2,
    borderWidth: StyleSheet.hairlineWidth,
  },
  reactionEmoji: {
    fontSize: 16,
  },
  reactionCount: {
    fontSize: 12,
    marginLeft: 2,
  },
});
