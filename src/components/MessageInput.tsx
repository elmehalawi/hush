import React, {
  useState,
  useRef,
  useImperativeHandle,
  forwardRef,
  useEffect,
  useCallback,
  useMemo,
} from 'react';
import {
  View,
  TextInput,
  StyleSheet,
  useColorScheme,
  Text,
  ScrollView,
  TouchableOpacity,
  NativeModules,
  NativeEventEmitter,
} from 'react-native';
import {GlassView} from './GlassView';
import {GlassButton} from './GlassButton';
import {LinkPreviewCard} from './LinkPreviewCard';
import {GroupMember, Mention, Message, useSignalStore} from '../store/signalStore';
import {memberName, mentionMatches, shiftMentions, trimWithMentions} from '../utils/mentions';
import {AttachmentThumbnail} from './AttachmentThumbnail';
import {
  findFirstUrl,
  fetchLinkPreview,
  LinkPreviewResult,
} from '../utils/linkPreview';

const {PresageModule, CommandPaletteModule, MentionModule} = NativeModules;
const commandEmitter = CommandPaletteModule
  ? new NativeEventEmitter(CommandPaletteModule)
  : null;

const mentionEmitter = MentionModule ? new NativeEventEmitter(MentionModule) : null;

const NO_MEMBERS: GroupMember[] = [];
const NO_MESSAGES: Message[] = [];

interface PendingAttachment {
  path: string;
  name: string;
  type: 'image' | 'video' | 'file';
  thumbnailPath?: string;
}

interface LinkPreviewSendData {
  url: string;
  title?: string;
  description?: string;
  imagePath?: string;
  date?: number;
}

export interface ReplyingTo {
  id: number;
  authorId: string;
  authorName: string;
  text?: string;
  mentions?: Mention[];
}

interface MessageInputProps {
  onSend: (text: string, attachmentPaths?: string[], linkPreviews?: LinkPreviewSendData[], replyingTo?: ReplyingTo, mentions?: Mention[]) => Promise<void> | void;
  disabled?: boolean;
  channelId?: string;
}

export interface MessageInputHandle {
  focus: () => void;
  insertText: (letter: string) => void;
  addFiles: (paths: string[]) => void;
  setReplyingTo: (reply: ReplyingTo | null) => void;
}

function getFileType(path: string): 'image' | 'video' | 'file' {
  const ext = path.split('.').pop()?.toLowerCase() || '';
  if (['jpg', 'jpeg', 'png', 'gif', 'webp', 'heic', 'heif', 'bmp', 'tiff'].includes(ext)) {
    return 'image';
  }
  if (['mp4', 'mov', 'avi', 'mkv', 'webm', '3gp', 'm4v'].includes(ext)) {
    return 'video';
  }
  return 'file';
}

function getFileName(path: string): string {
  return path.split('/').pop() || path;
}

export const MessageInput = forwardRef<MessageInputHandle, MessageInputProps>(
  function MessageInput({onSend, disabled, channelId}, ref) {
    const [text, setText] = useState('');
    const [attachments, setAttachments] = useState<PendingAttachment[]>([]);
    const [replyingTo, setReplyingTo] = useState<ReplyingTo | null>(null);
    const [stagedPreview, setStagedPreview] =
      useState<LinkPreviewResult | null>(null);
    const [previewLoading, setPreviewLoading] = useState(false);
    const previewAbortRef = useRef<AbortController | null>(null);
    const lastPreviewUrlRef = useRef<string | null>(null);
    const dismissedUrlRef = useRef<string | null>(null);
    const previewDebounceRef = useRef<ReturnType<typeof setTimeout> | null>(
      null,
    );
    const isDark = useColorScheme() === 'dark';
    const inputRef = useRef<TextInput>(null);
    const sendingRef = useRef(false);

    // Mentions in the draft. Native inserts "@Name" into the text and says who
    // it is; from then on they're followed through edits here.
    const [mentions, setMentions] = useState<Mention[]>([]);
    const mentionsRef = useRef<Mention[]>([]);
    const textRef = useRef('');
    const arrivingMentionRef = useRef<Mention | null>(null);

    const changeText = useCallback((next: string) => {
      let updated = shiftMentions(mentionsRef.current, textRef.current, next);
      const arriving = arrivingMentionRef.current;
      if (arriving && mentionMatches(next, arriving)) {
        updated = [...updated, arriving];
        arrivingMentionRef.current = null;
      }
      textRef.current = next;
      mentionsRef.current = updated;
      setMentions(updated);
      setText(next);
    }, []);

    useEffect(() => {
      const sub = mentionEmitter?.addListener('onMentionSelected', (mention: Mention) => {
        // The text it goes with can arrive before or after this
        arrivingMentionRef.current = mention;
        changeText(textRef.current);
      });
      return () => sub?.remove();
    }, [changeText]);

    // Offer the group's other members, by the names the user knows them by.
    // As in Signal, there's no one to mention outside a group.
    const channels = useSignalStore(s => s.channels);
    const userId = useSignalStore(s => s.userId);
    const members = useSignalStore(s => channelId ? s.groupMembers[channelId] : undefined) || NO_MEMBERS;
    const channelMessages = useSignalStore(s => channelId ? s.messages[channelId] : undefined) || NO_MESSAGES;
    const candidatesJson = useMemo(() => JSON.stringify(
      members
        .filter(m => !m.isSelf)
        .map(m => ({
          uuid: m.uuid,
          name: memberName(m.uuid, userId, channels, channelMessages, members),
          avatarPath: m.avatarPath ?? channels.find(c => c.id === m.uuid)?.avatarPath,
        }))
        .sort((a, b) => a.name.localeCompare(b.name)),
    ), [members, channels, userId, channelMessages]);
    useEffect(() => {
      MentionModule?.setCandidates(JSON.parse(candidatesJson));
    }, [candidatesJson]);

    // The draft stays put when switching chats, so only people in this one count
    const activeMentions = useMemo(
      () => mentions.filter(m => members.some(member => member.uuid === m.uuid)),
      [mentions, members],
    );
    const hadMentionsRef = useRef(false);
    useEffect(() => {
      if (activeMentions.length > 0 || hadMentionsRef.current) {
        MentionModule?.setMentions(text, activeMentions);
      }
      hadMentionsRef.current = activeMentions.length > 0;
    }, [text, activeMentions]);

    useEffect(() => {
      setReplyingTo(null);
    }, [channelId]);

    useImperativeHandle(ref, () => ({
      focus: () => {
        inputRef.current?.focus();
      },
      insertText: (letter: string) => {
        changeText(textRef.current + letter);
        sendingRef.current = false;
        inputRef.current?.focus();
      },
      addFiles: (paths: string[]) => {
        if (paths && paths.length > 0) {
          addFilePaths(paths);
        }
      },
      setReplyingTo: (reply: ReplyingTo | null) => {
        setReplyingTo(reply);
        if (reply) {
          inputRef.current?.focus();
        }
      },
    }));

    const addFilePaths = useCallback(async (paths: string[]) => {
      // Immediately add attachments without thumbnails for instant UI feedback
      const newAttachments: PendingAttachment[] = paths.map(path => ({
        path,
        name: getFileName(path),
        type: getFileType(path),
      }));
      setAttachments(prev => [...prev, ...newAttachments]);

      // Generate thumbnails in background and update as they complete
      for (const att of newAttachments) {
        let thumbnailPath: string | undefined;
        try {
          if (att.type === 'image' && PresageModule) {
            thumbnailPath = await PresageModule.generateImageThumbnail(att.path);
          } else if (att.type === 'video' && PresageModule) {
            thumbnailPath = await PresageModule.generateVideoThumbnailAtPath(att.path);
          } else if (att.type === 'file' && PresageModule) {
            thumbnailPath = await PresageModule.getFileIcon(att.path);
          }
        } catch {
          // ignore thumbnail errors
        }
        if (thumbnailPath) {
          setAttachments(prev =>
            prev.map(a => a.path === att.path ? {...a, thumbnailPath} : a),
          );
        }
      }
    }, []);

    const removeAttachment = useCallback((index: number) => {
      setAttachments(prev => prev.filter((_, i) => i !== index));
    }, []);

    const handleSend = () => {
      if (sendingRef.current) return;
      const {text: trimmed, mentions: sentMentions} = trimWithMentions(text, activeMentions);
      const hasAttachments = attachments.length > 0;

      if (trimmed.length > 0 || hasAttachments) {
        sendingRef.current = true;

        // Abort any in-flight preview fetch — never block send
        if (previewAbortRef.current) {
          previewAbortRef.current.abort();
          previewAbortRef.current = null;
        }

        const paths = hasAttachments
          ? attachments.map(a => a.path)
          : undefined;

        // Include staged preview if ready and not dismissed
        let linkPreviews: LinkPreviewSendData[] | undefined;
        if (stagedPreview) {
          linkPreviews = [
            {
              url: stagedPreview.url,
              title: stagedPreview.title,
              description: stagedPreview.description,
              imagePath: stagedPreview.imagePath,
              date: stagedPreview.date,
            },
          ];
        }

        // The message shows up in the chat straight away and tracks its own
        // delivery; a failed send stays there with a retry.
        onSend(trimmed, paths, linkPreviews, replyingTo || undefined, sentMentions);
      }
      changeText('');
      setAttachments([]);
      setReplyingTo(null);
      setStagedPreview(null);
      setPreviewLoading(false);
      lastPreviewUrlRef.current = null;
      dismissedUrlRef.current = null;
      setTimeout(() => { sendingRef.current = false; }, 100);
    };

    const handleTextChange = (newText: string) => {
      sendingRef.current = false;
      changeText(newText);

      // Debounced URL detection for link preview
      if (previewDebounceRef.current) {
        clearTimeout(previewDebounceRef.current);
      }
      previewDebounceRef.current = setTimeout(() => {
        const url = findFirstUrl(newText);

        // No URL found — clear preview
        if (!url) {
          if (previewAbortRef.current) {
            previewAbortRef.current.abort();
            previewAbortRef.current = null;
          }
          setStagedPreview(null);
          setPreviewLoading(false);
          lastPreviewUrlRef.current = null;
          return;
        }

        // Same URL as last fetch — skip
        if (url === lastPreviewUrlRef.current) return;

        // URL was dismissed by user — skip
        if (url === dismissedUrlRef.current) return;

        // New URL — fetch preview
        lastPreviewUrlRef.current = url;
        if (previewAbortRef.current) {
          previewAbortRef.current.abort();
        }
        const controller = new AbortController();
        previewAbortRef.current = controller;
        setPreviewLoading(true);
        setStagedPreview(null);

        fetchLinkPreview(url, controller.signal)
          .then(result => {
            if (controller.signal.aborted) return;
            if (result) {
              setStagedPreview(result);
            }
            setPreviewLoading(false);
          })
          .catch(() => {
            if (!controller.signal.aborted) {
              setPreviewLoading(false);
            }
          });
      }, 500);
    };

    const handleDismissPreview = useCallback(() => {
      if (stagedPreview) {
        dismissedUrlRef.current = stagedPreview.url;
      }
      setStagedPreview(null);
      setPreviewLoading(false);
      if (previewAbortRef.current) {
        previewAbortRef.current.abort();
        previewAbortRef.current = null;
      }
    }, [stagedPreview]);

    const handlePickFiles = useCallback(async () => {
      if (!PresageModule) {
        return;
      }
      try {
        const paths: string[] = await PresageModule.pickFiles();
        if (paths && paths.length > 0) {
          addFilePaths(paths);
        }
      } catch {
        // ignore picker errors
      }
    }, [addFilePaths]);

    // Listen for paste events from native key monitor
    useEffect(() => {
      if (!commandEmitter || !PresageModule) return;

      const pasteSub = commandEmitter.addListener(
        'onPasteFiles',
        async (event: {hasFiles: boolean; hasImage: boolean}) => {
          try {
            if (event.hasFiles) {
              const paths: string[] = await PresageModule.getClipboardFiles();
              if (paths && paths.length > 0) {
                addFilePaths(paths);
              }
            } else if (event.hasImage) {
              const path: string | null =
                await PresageModule.getClipboardImage();
              if (path) {
                addFilePaths([path]);
              }
            }
          } catch {
            // ignore clipboard errors
          }
        },
      );

      return () => {
        pasteSub.remove();
      };
    }, [addFilePaths]);

    const hasContent = text.trim().length > 0 || attachments.length > 0;
    const hasAttachments = attachments.length > 0;
    const hasPreview = stagedPreview !== null || previewLoading;
    const hasReply = replyingTo !== null;

    return (
      <View style={styles.container}>
          <GlassView
            style={[
              styles.inputWrapper,
              (hasAttachments || hasPreview || hasReply) && styles.inputWrapperExpanded,
            ]}
            cornerRadius={24}>
            <View style={[styles.replyBanner, !hasReply && {height: 0, overflow: 'hidden', paddingVertical: 0, borderBottomWidth: 0}]}>
              {hasReply && (
                <>
                  <View style={styles.replyBarIndicator} />
                  <View style={styles.replyContent}>
                    <Text style={[styles.replyAuthor, isDark && {color: '#7CB8F0'}]} numberOfLines={1}>
                      {replyingTo!.authorName}
                    </Text>
                    {replyingTo!.text ? (
                      <Text style={[styles.replyText, isDark && {color: '#AAAAAA'}]} numberOfLines={1}>
                        {replyingTo!.text}
                      </Text>
                    ) : null}
                  </View>
                  <TouchableOpacity
                    style={styles.replyDismiss}
                    onPress={() => setReplyingTo(null)}>
                    <Text style={styles.replyDismissIcon}>{'\u2715'}</Text>
                  </TouchableOpacity>
                </>
              )}
            </View>
            {hasPreview && (
              <View style={styles.linkPreviewStaged}>
                <LinkPreviewCard
                  url={stagedPreview?.url || lastPreviewUrlRef.current || ''}
                  title={stagedPreview?.title}
                  description={stagedPreview?.description}
                  image={
                    stagedPreview?.imagePath
                      ? {uri: `file://${stagedPreview.imagePath}`}
                      : undefined
                  }
                  loading={previewLoading}
                  onDismiss={handleDismissPreview}
                />
              </View>
            )}
            {hasAttachments && (
              <ScrollView
                horizontal
                showsHorizontalScrollIndicator={false}
                style={styles.previewRow}
                contentContainerStyle={styles.previewRowContent}>
                {attachments.map((attachment, index) => (
                  <View key={`${attachment.path}-${index}`} style={styles.previewItem}>
                    <AttachmentThumbnail
                      size={72}
                      kind={attachment.type}
                      filePath={attachment.path}
                      thumbnailPath={attachment.thumbnailPath}
                      borderRadius={10}
                    />
                    {attachment.type === 'file' && (
                      <Text
                        style={[
                          styles.fileName,
                          isDark && {color: '#CCCCCC'},
                        ]}
                        numberOfLines={1}>
                        {attachment.name}
                      </Text>
                    )}
                    <TouchableOpacity
                      style={styles.removeButton}
                      onPress={() => removeAttachment(index)}>
                      <Text style={styles.removeIcon}>✕</Text>
                    </TouchableOpacity>
                  </View>
                ))}
              </ScrollView>
            )}
            <TextInput
              ref={inputRef}
              style={[styles.input, isDark && {color: '#FFFFFF'}]}
              value={text}
              onChangeText={handleTextChange}
              placeholder="Signal Message"
              placeholderTextColor="#9e9e9e"
              multiline
              submitBehavior="submit"
              blurOnSubmit={false}
              onSubmitEditing={handleSend}
              editable={!disabled}
            />
          </GlassView>
          <GlassButton
            style={styles.sendButton}
            symbolName="plus"
            onPress={handlePickFiles}
            disabled={disabled}
          />
          <GlassButton
            style={styles.sendButton}
            symbolName="arrow.up"
            bezelColor="#007AFF"
            onPress={handleSend}
            disabled={disabled || !hasContent}
          />
        </View>
    );
  },
);

const styles = StyleSheet.create({
  container: {
    flexDirection: 'row',
    alignItems: 'flex-end',
    padding: 12,
  },
  inputWrapper: {
    flex: 1,
    minHeight: 40,
    maxHeight: 120,
    marginRight: 8,
  },
  inputWrapperExpanded: {
    maxHeight: 400,
  },
  input: {
    minHeight: 40,
    paddingHorizontal: 16,
    paddingVertical: 10,
    fontSize: 15,
    backgroundColor: 'transparent',
  },
  sendButton: {
    width: 40,
    height: 40,
    marginLeft: 4,
  },
  replyBanner: {
    flexDirection: 'row',
    alignItems: 'center',
    paddingHorizontal: 12,
    paddingVertical: 8,
    borderBottomWidth: StyleSheet.hairlineWidth,
    borderBottomColor: 'rgba(128, 128, 128, 0.3)',
  },
  replyBarIndicator: {
    width: 3,
    alignSelf: 'stretch',
    backgroundColor: '#2196f3',
    borderRadius: 1.5,
    marginRight: 8,
  },
  replyContent: {
    flex: 1,
  },
  replyAuthor: {
    fontSize: 12,
    fontWeight: '600',
    color: '#2196f3',
  },
  replyText: {
    fontSize: 12,
    color: '#666666',
    marginTop: 1,
  },
  replyDismiss: {
    width: 20,
    height: 20,
    borderRadius: 10,
    backgroundColor: 'rgba(128, 128, 128, 0.3)',
    alignItems: 'center',
    justifyContent: 'center',
    marginLeft: 8,
  },
  replyDismissIcon: {
    fontSize: 10,
    color: '#999999',
    fontWeight: '600',
  },
  linkPreviewStaged: {
    paddingHorizontal: 12,
    paddingTop: 8,
    paddingBottom: 4,
    borderBottomWidth: StyleSheet.hairlineWidth,
    borderBottomColor: 'rgba(128, 128, 128, 0.3)',
  },
  previewRow: {
    maxHeight: 100,
    borderBottomWidth: StyleSheet.hairlineWidth,
    borderBottomColor: 'rgba(128, 128, 128, 0.3)',
  },
  previewRowContent: {
    paddingHorizontal: 12,
    paddingVertical: 8,
    gap: 8,
  },
  previewItem: {
    alignItems: 'center',
    width: 80,
  },
  fileName: {
    fontSize: 10,
    color: '#666666',
    marginTop: 2,
    textAlign: 'center',
    width: 72,
  },
  removeButton: {
    position: 'absolute',
    top: -4,
    right: 0,
    width: 20,
    height: 20,
    borderRadius: 10,
    backgroundColor: 'rgba(128, 128, 128, 0.8)',
    justifyContent: 'center',
    alignItems: 'center',
  },
  removeIcon: {
    color: '#FFFFFF',
    fontSize: 11,
    fontWeight: '600',
  },
});
