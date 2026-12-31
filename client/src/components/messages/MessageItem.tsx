import {
  Component,
  Show,
  createMemo,
  createEffect,
  For,
  onMount,
  onCleanup,
  createSignal,
  createResource,
  lazy,
  Suspense,
} from "solid-js";
import { marked } from "marked";
// A security notice (C28) only in the Kaiku DM: its card and actions load then.
const SecurityNoticeCard = lazy(() => import("@/components/security/SecurityNoticeCard"));
import { LazyErrorBoundary } from "@/components/ui/LazyFallback";
import { createIsolatedPurifier, LINK_URI_REGEXP } from "@/lib/sanitizer";
import {
  File,
  Download,
  Copy,
  Link,
  Hash,
  Trash2,
  Flag,
  MessageSquareMore,
  Pencil,
  Pin,
} from "lucide-solid";
import type { Message } from "@/lib/types";
import { openExternal } from "@/lib/openExternal";
import { formatTimestamp } from "@/lib/utils";
import { formatTime } from "@/i18n/format";
import Avatar from "@/components/ui/Avatar";
import CodeBlock from "@/components/ui/CodeBlock";
import BlurhashPlaceholder from "@/components/ui/BlurhashPlaceholder";
import ImageLightbox from "@/components/ui/ImageLightbox";
import ReactionBar from "./ReactionBar";
import ThreadIndicator from "./ThreadIndicator";
// Embeds/components only render on bot messages — lazy-load so they stay out of
// the startup-critical entry chunk.
const MessageEmbeds = lazy(() => import("./MessageEmbeds"));
const MessageComponents = lazy(() => import("./MessageComponents"));
import MessageActions, { QUICK_EMOJIS } from "./MessageActions";
import {
  addReaction,
  removeReaction,
  deleteMessage,
  editMessage,
} from "@/lib/tauri";
import {
  getAttachmentUrl,
  invalidateAttachmentUrl,
  isAttachmentTooLarge,
} from "@/lib/attachmentUrls";
import {
  showContextMenu,
  showContextMenuAt,
  type ContextMenuEntry,
} from "@/components/ui/ContextMenu";
import { createLongPress } from "@/lib/createLongPress";
import { currentUser } from "@/stores/auth";
import { showUserContextMenu, triggerReport } from "@/lib/contextMenuBuilders";
import { spoilerExtension } from "@/lib/markdown/spoilerExtension";
import { openThread } from "@/stores/threads";
import { pinMessageAction, unpinMessageAction } from "@/stores/channelPins";
import { memberHasPermission } from "@/stores/permissions";
import { isGuildOwner } from "@/stores/guilds";
import { PermissionBits } from "@/lib/permissionConstants";
import { authState } from "@/stores/auth";
import { removeMessage, updateMessage, editingMessageId, setEditingMessageId } from "@/stores/messages";
import { showToast } from "@/components/ui/Toast";
import { t } from "@/i18n";
import { CHAT_SEND_ERRORS, errorText } from "@/i18n/errors";

interface MessageItemProps {
  message: Message;
  /** If true, shows compact version without avatar/name (for grouped messages) */
  compact?: boolean;
  /** Guild ID for custom emoji support in reactions */
  guildId?: string;
  /** If true, suppresses thread indicator and "Reply in Thread" actions (when rendered inside ThreadSidebar) */
  isInsideThread?: boolean;
  /** Whether threads are enabled for this guild (default true) */
  threadsEnabled?: boolean;
}

// Configure marked for GitHub Flavored Markdown
marked.setOptions({
  breaks: true,
  gfm: true,
});

marked.use({ extensions: [spoilerExtension] });

// Configure DOMPurify for safe HTML rendering (XSS prevention)
const PURIFY_CONFIG = {
  ALLOWED_TAGS: [
    "p",
    "br",
    "strong",
    "em",
    "code",
    "pre",
    "a",
    "ul",
    "ol",
    "li",
    "blockquote",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "del",
    "s",
    "table",
    "thead",
    "tbody",
    "tr",
    "th",
    "td",
    "span",
    "mark",
  ],
  ALLOWED_ATTR: ["href", "target", "rel", "class", "data-spoiler"],
  ALLOWED_URI_REGEXP: LINK_URI_REGEXP,
  ALLOW_DATA_ATTR: false,
  RETURN_TRUSTED_TYPE: false as const,
};

// Isolated DOMPurify instance (shared link-hardening hook pre-registered);
// hooks below apply only to message sanitization, not other consumers.
const purifier = createIsolatedPurifier();

// Restrict class attribute values to prevent CSS-based UI spoofing
const ALLOWED_CLASSES = new Set([
  "mention-everyone",
  "mention-user",
  "spoiler",
]);
purifier.addHook("uponSanitizeAttribute", (_node, data) => {
  if (data.attrName === "class") {
    const filtered = data.attrValue
      .split(/\s+/)
      .filter((cls) => ALLOWED_CLASSES.has(cls))
      .join(" ");
    data.attrValue = filtered;
    if (!filtered) data.keepAttr = false;
  }
});

const sanitizeHtml = (html: string): string => {
  return purifier.sanitize(html, PURIFY_CONFIG) as string;
};

/**
 * Highlight @mentions in text before markdown parsing.
 * Protects inline code spans from modification, then wraps
 * @everyone, @here, and @username in styled <mark> tags.
 */
function highlightMentions(text: string): string {
  // Protect inline code spans from mention processing
  const codeSpans: string[] = [];
  let processed = text.replace(/`[^`]+`/g, (match) => {
    codeSpans.push(match);
    return `\x00CODE${codeSpans.length - 1}\x00`;
  });

  // Escape any existing mark/span tags to prevent injection via user HTML
  processed = processed.replace(/<\/?(?:mark|span)\b[^>]*>/gi, (match) =>
    match.replace(/</g, "&lt;").replace(/>/g, "&gt;"),
  );

  // @everyone and @here -- high-visibility (only after whitespace or start of string)
  processed = processed.replace(
    /(?<=\s|^)@(everyone|here)\b/g,
    '<mark class="mention-everyone">@$1</mark>',
  );

  // @username -- normal mention (2-32 chars, alphanumeric + underscore only)
  processed = processed.replace(
    /(?<=\s|^)@([a-zA-Z0-9_]{2,32})\b/g,
    (match, username) => {
      if (username === "everyone" || username === "here") return match;
      return `<mark class="mention-user">@${username}</mark>`;
    },
  );

  // Restore inline code spans. The \x00 sentinel is a deliberate,
  // non-user-reachable placeholder (matches the protect step above).
  processed = processed.replace(
    // eslint-disable-next-line no-control-regex
    /\x00CODE(\d+)\x00/g,
    (_, idx) => codeSpans[parseInt(idx)],
  );
  return processed;
}

interface CodeBlockData {
  type: "code";
  language: string;
  code: string;
}

interface TextBlock {
  type: "text";
  html: string;
}

type ContentBlock = CodeBlockData | TextBlock;

/**
 * URL for an attachment or its variant without the access token in it
 * (C24): a cached presigned URL, or a blob URL when presigning fails.
 */
function fetchSignedUrl(
  attachmentId: string,
  variant?: string,
  sizeHint?: number,
): Promise<string> {
  return getAttachmentUrl(attachmentId, variant, { sizeHint });
}


// ---- Module-level lightbox state ----
const [lightboxSrc, setLightboxSrc] = createSignal<string | null>(null);

// ---- Module-level spoiler reveal state ----
// Persists revealed spoilers across component remounts (e.g. virtual scroll).
// Key format: `${messageId}:${spoilerIndex}` (0-based index within a message).
const [revealedSpoilers, setRevealedSpoilers] = createSignal<Set<string>>(
  new Set(),
);

/**
 * Mark a spoiler as revealed and persist it in the session-scoped set.
 */
function revealSpoiler(messageId: string, spoilerIndex: number): void {
  const key = `${messageId}:${spoilerIndex}`;
  setRevealedSpoilers((prev) => {
    const next = new Set(prev);
    next.add(key);
    return next;
  });
}

/**
 * Check whether a spoiler has been revealed in this session.
 */
function isSpoilerRevealed(messageId: string, spoilerIndex: number): boolean {
  return revealedSpoilers().has(`${messageId}:${spoilerIndex}`);
}

// ---- Module-level singleton for Alt+1..4 reaction shortcuts ----
// One global listener instead of one per rendered MessageItem.
let reactionShortcutHandler: ((emoji: string) => void) | null = null;
let reactionListenerRegistered = false;

function ensureReactionShortcutListener() {
  if (reactionListenerRegistered) return;
  reactionListenerRegistered = true;
  document.addEventListener("keydown", (e: KeyboardEvent) => {
    if (!e.altKey || !reactionShortcutHandler) return;
    const tag = document.activeElement?.tagName;
    if (tag === "TEXTAREA" || tag === "INPUT") return;
    if (editingMessageId()) return;

    const index = parseInt(e.key, 10) - 1;
    if (index >= 0 && index < QUICK_EMOJIS.length) {
      e.preventDefault();
      reactionShortcutHandler(QUICK_EMOJIS[index]);
    }
  });
}

/** A security message whose notice is missing, or whose card cannot load. */
const SecurityNoticeMissing: Component = () => (
  <p class="px-4 py-2 text-base text-text-secondary" data-testid="security-notice-missing">
    {t("security.notice.missing")}
  </p>
);

const MessageItem: Component<MessageItemProps> = (props) => {
  let contentRef: HTMLDivElement | undefined;

  const author = () => props.message.author;
  const isEdited = () => !!props.message.edited_at;
  const isOwn = () => currentUser()?.id === props.message.author.id;
  const isBeingEdited = () => editingMessageId() === props.message.id;
  const [editContent, setEditContent] = createSignal("");
  const [isSavingEdit, setIsSavingEdit] = createSignal(false);
  let editTextareaRef: HTMLTextAreaElement | undefined;

  const startEdit = () => {
    if (props.message.encrypted) return;
    setEditContent(props.message.content);
    setEditingMessageId(props.message.id);
  };

  const cancelEdit = () => {
    if (editingMessageId() === props.message.id) {
      setEditingMessageId(null);
    }
  };

  const saveEdit = async () => {
    const newContent = editContent().trim();
    if (!newContent || newContent === props.message.content) {
      cancelEdit();
      return;
    }

    setIsSavingEdit(true);
    try {
      const updated = await editMessage(props.message.id, newContent);
      updateMessage(updated);
      setEditingMessageId(null);
    } catch (err) {
      console.error("Failed to edit message:", err);
      showToast({
        type: "error",
        title: t("chat.message.editFailed.title"),
        message: errorText(
          err,
          "chat.message.editFailed.message",
          CHAT_SEND_ERRORS.byCode,
          CHAT_SEND_ERRORS.byStatus,
        ),
        duration: 5000,
      });
    } finally {
      setIsSavingEdit(false);
    }
  };

  const handleEditKeyDown = (e: KeyboardEvent) => {
    if (e.key === "Escape") {
      e.preventDefault();
      cancelEdit();
    } else if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      void saveEdit();
    }
  };

  const resizeEditTextarea = () => {
    if (!editTextareaRef) return;
    editTextareaRef.style.height = "auto";
    const newHeight = Math.min(Math.max(editTextareaRef.scrollHeight, 24), 192);
    editTextareaRef.style.height = `${newHeight}px`;
  };

  // Reset editing state if this component unmounts mid-edit (e.g., channel navigation)
  onCleanup(() => {
    if (editingMessageId() === props.message.id) {
      setEditingMessageId(null);
    }
  });

  const hasReactions = () =>
    props.message.reactions && props.message.reactions.length > 0;

  // Register the singleton keydown listener once
  onMount(() => ensureReactionShortcutListener());

  const handleAddReaction = async (emoji: string) => {
    try {
      await addReaction(props.message.channel_id, props.message.id, emoji);
    } catch (err) {
      console.error("Failed to add reaction:", err);
      showToast({
        type: "error",
        title: t("chat.message.reactionFailed.title"),
        message: t("chat.message.addReactionFailed"),
        duration: 8000,
      });
    }
  };

  const handleRemoveReaction = async (emoji: string) => {
    try {
      await removeReaction(props.message.channel_id, props.message.id, emoji);
    } catch (err) {
      console.error("Failed to remove reaction:", err);
      showToast({
        type: "error",
        title: t("chat.message.reactionFailed.title"),
        message: t("chat.message.removeReactionFailed"),
        duration: 8000,
      });
    }
  };

  const isImage = (mimeType: string) => mimeType.startsWith("image/");

  // Check if current user can pin/unpin in this guild
  const canPin = createMemo(() => {
    const guildId = props.guildId;
    const userId = authState.user?.id;
    if (!guildId || !userId) return false;
    const isOwner = isGuildOwner(guildId, userId);
    return isOwner || memberHasPermission(guildId, userId, isOwner, PermissionBits.PIN_MESSAGES);
  });

  // Parse markdown and extract code blocks for separate rendering
  const contentBlocks = createMemo((): ContentBlock[] => {
    const content = props.message.content;

    try {
      const blocks: ContentBlock[] = [];

      // Split content by fenced code blocks
      const codeBlockRegex = /```(\w+)?\s*\n?([\s\S]*?)```/g;
      let lastIndex = 0;
      let match;

      while ((match = codeBlockRegex.exec(content)) !== null) {
        if (match.index > lastIndex) {
          const text = content.substring(lastIndex, match.index);
          if (text.trim()) {
            const html = sanitizeHtml(
              marked.parse(highlightMentions(text), { async: false }) as string,
            );
            blocks.push({ type: "text", html });
          }
        }

        blocks.push({
          type: "code",
          language: match[1] || "plaintext",
          code: match[2].trim(),
        });

        lastIndex = match.index + match[0].length;
      }

      if (lastIndex < content.length) {
        const text = content.substring(lastIndex);
        if (text.trim()) {
          const html = sanitizeHtml(
            marked.parse(highlightMentions(text), { async: false }) as string,
          );
          blocks.push({ type: "text", html });
        }
      }

      if (blocks.length === 0) {
        const html = sanitizeHtml(
          marked.parse(highlightMentions(content), { async: false }) as string,
        );
        blocks.push({ type: "text", html });
      }

      return blocks;
    } catch (err) {
      console.error("Failed to parse message content:", err);
      // Fallback: render plain text safely
      const safeText = purifier.sanitize(content, {
        ALLOWED_TAGS: [],
        ALLOWED_ATTR: [],
      }) as string;
      return [{ type: "text", html: safeText }];
    }
  });

  // Setup spoiler click-to-reveal functionality.
  // Uses createEffect so listeners are re-attached when the content div
  // remounts after exiting edit mode (Show unmounts/remounts children) and
  // when the content is re-rendered after an edit.
  createEffect(() => {
    contentBlocks();
    // Only attach when NOT editing (content div is mounted)
    if (isBeingEdited()) return;

    // Wait for next frame so contentRef is populated after Show remount
    requestAnimationFrame(() => {
      if (!contentRef) return;

      const messageId = props.message.id;
      const spoilerEls = contentRef.querySelectorAll(
        '.spoiler[data-spoiler="true"]',
      );

      spoilerEls.forEach((spoiler, index) => {
        // Restore previously revealed state
        if (isSpoilerRevealed(messageId, index)) {
          (spoiler as HTMLElement).classList.add("revealed");
        }

        const handler: EventListener = function (this: HTMLElement) {
          this.classList.add("revealed");
          revealSpoiler(messageId, index);
        };
        spoiler.addEventListener("click", handler);
      });
    });
  });

  const buildContextMenuItems = (): ContextMenuEntry[] => {
    const msg = props.message;

    const items: ContextMenuEntry[] = [
      {
        label: t("chat.message.menu.copyText"),
        icon: Copy,
        action: () => navigator.clipboard.writeText(msg.content),
      },
      {
        label: t("chat.message.menu.copyLink"),
        icon: Link,
        action: () =>
          navigator.clipboard.writeText(
            `${window.location.origin}/channels/${msg.channel_id}/${msg.id}`,
          ),
      },
      {
        label: t("chat.message.menu.copyId"),
        icon: Hash,
        action: () => navigator.clipboard.writeText(msg.id),
      },
    ];

    // Pin/Unpin (only if user has PIN_MESSAGES permission)
    if (canPin()) {
      items.push(
        { separator: true },
        {
          label: msg.pinned ? t("chat.message.menu.unpin") : t("chat.message.menu.pin"),
          icon: Pin,
          action: async () => {
            try {
              if (msg.pinned) {
                await unpinMessageAction(msg.channel_id, msg.id);
              } else {
                await pinMessageAction(msg.channel_id, msg.id);
              }
            } catch (e) {
              showToast({ type: "error", title: t("chat.message.pinFailed") });
            }
          },
        },
      );
    }

    // Only show "Reply in Thread" for top-level messages, not inside ThreadSidebar, and only when threads are enabled
    if (
      !msg.parent_id &&
      !props.isInsideThread &&
      props.threadsEnabled !== false
    ) {
      items.push(
        { separator: true },
        {
          label: t("chat.message.replyInThread"),
          icon: MessageSquareMore,
          action: () => openThread(msg),
        },
      );
    }

    if (!isOwn()) {
      items.push(
        { separator: true },
        {
          label: t("chat.message.menu.report"),
          icon: Flag,
          danger: true,
          action: () => {
            triggerReport({
              userId: msg.author.id,
              username: msg.author.username,
              messageId: msg.id,
            });
          },
        },
      );
    }

    if (isOwn()) {
      if (!msg.encrypted) {
        items.push(
          { separator: true },
          {
            label: t("chat.message.edit"),
            icon: Pencil,
            action: () => startEdit(),
          },
        );
      }
      items.push(
        ...(!msg.encrypted ? [] : [{ separator: true } as ContextMenuEntry]),
        {
          label: t("chat.message.menu.delete"),
          icon: Trash2,
          danger: true,
          action: async () => {
            if (confirm(t("chat.message.deleteConfirm"))) {
              try {
                await deleteMessage(msg.id);
                removeMessage(msg.channel_id, msg.id);
              } catch (e) {
                console.error("Failed to delete message:", e);
              }
            }
          },
        },
      );
    }

    return items;
  };

  const longPress = createLongPress((x, y) => {
    showContextMenuAt(x, y, buildContextMenuItems());
  });

  const handleContextMenu = (e: MouseEvent) => {
    longPress.onContextMenu(e);
    if (!e.defaultPrevented) {
      showContextMenu(e, buildContextMenuItems());
    }
  };

  return (
    <Show
      when={props.message.message_type !== "security"}
      fallback={
        // A security message never gets the message toolbar, reactions or
        // replies, also when its notice is missing (Fable review m3).
        <Show when={props.message.security_notice} fallback={<SecurityNoticeMissing />}>
          {(notice) => (
            // The card is a lazy chunk: if it cannot load, the notice still
            // points to the security log.
            <LazyErrorBoundary name="SecurityNoticeCard" fallback={<SecurityNoticeMissing />}>
              <Suspense fallback={null}>
                <SecurityNoticeCard notice={notice()} meId={currentUser()?.id ?? ""} />
              </Suspense>
            </LazyErrorBoundary>
          )}
        </Show>
      }
    >
    <Show
      when={props.message.message_type !== "system"}
      fallback={
        <div class="flex items-center justify-center gap-2 py-2 px-4 text-xs text-text-secondary">
          <Pin class="w-3 h-3 flex-shrink-0" />
          <span>
            <strong class="text-text-primary">{props.message.author.display_name}</strong>
            {` ${props.message.content}`}
          </span>
        </div>
      }
    >
    <div
      data-testid="message-item"
      onContextMenu={handleContextMenu}
      onPointerDown={longPress.onPointerDown}
      onPointerUp={longPress.onPointerUp}
      onPointerCancel={longPress.onPointerCancel}
      onPointerMove={longPress.onPointerMove}
      onMouseEnter={() => {
        reactionShortcutHandler = handleAddReaction;
      }}
      onMouseLeave={() => {
        reactionShortcutHandler = null;
      }}
      class={`group relative flex gap-4 px-4 py-0.5 hover:bg-white/3 transition-colors ${
        props.compact ? "mt-0" : "mt-4"
      } ${isBeingEdited() ? "bg-accent-primary/5 ring-1 ring-accent-primary/20 rounded-lg" : ""}`}
    >
      {/* Avatar column */}
      <div class="w-10 flex-shrink-0">
        <Show when={!props.compact}>
          <div
            onContextMenu={(e: MouseEvent) => {
              // Suppress native context menu if a long-press just fired on the
              // parent message row — prevents triple-stacking native + message + user menus.
              longPress.onContextMenu(e);
              e.stopPropagation();
              // Webhook authors are not users — no profile menu.
              if (!e.defaultPrevented && !props.message.webhook_id) {
                showUserContextMenu(e, {
                  id: author().id,
                  username: author().username,
                  display_name: author().display_name,
                });
              }
            }}
          >
            <Avatar
              src={author().avatar_url}
              alt={author().display_name}
              status={author().status}
              size="md"
            />
          </div>
        </Show>
        <Show when={props.compact}>
          {/* Show timestamp on hover for compact messages */}
          <span class="block whitespace-nowrap text-[11px] text-text-secondary opacity-0 group-hover:opacity-100 transition-opacity select-none leading-6">
            {formatTime(props.message.created_at)}
          </span>
        </Show>
      </div>

      {/* Message Actions Toolbar (shown on hover) */}
      <MessageActions
        onAddReaction={handleAddReaction}
        onShowContextMenu={handleContextMenu}
        guildId={props.guildId}
        isThreadReply={!!props.message.parent_id || !!props.isInsideThread}
        onReplyInThread={
          props.isInsideThread ? undefined : () => openThread(props.message)
        }
        threadsEnabled={props.threadsEnabled}
        isOwn={isOwn()}
        onEdit={props.message.encrypted ? undefined : startEdit}
      />

      {/* Content column */}
      <div class="flex-1 min-w-0">
        <Show when={!props.compact}>
          <div class="flex items-baseline gap-2 mb-0.5">
            <span
              class="font-semibold text-text-primary hover:underline cursor-pointer transition-colors"
              onContextMenu={(e: MouseEvent) => {
                // Suppress native context menu if long-press fired on parent row.
                longPress.onContextMenu(e);
                e.stopPropagation();
                // Webhook authors are not users — no profile menu.
                if (!e.defaultPrevented && !props.message.webhook_id) {
                  showUserContextMenu(e, {
                    id: author().id,
                    username: author().username,
                    display_name: author().display_name,
                  });
                }
              }}
            >
              {author().display_name}
            </span>
            <Show when={props.message.webhook_id}>
              <span
                data-testid="webhook-app-badge"
                class="px-1 py-px rounded text-[10px] font-bold uppercase bg-accent-primary/20 text-text-primary leading-4"
                title={t("chat.message.webhookTitle")}
              >
                {t("chat.message.webhookApp")}
              </span>
            </Show>
            <span class="text-xs text-text-secondary">
              {formatTimestamp(props.message.created_at)}
            </span>
            <Show when={props.message.pinned}>
              <Pin class="w-3 h-3 text-text-secondary inline-block ml-1" />
            </Show>
          </div>
        </Show>

        <Show
          when={!isBeingEdited()}
          fallback={
            <div class="mt-1">
              <textarea
                ref={(el) => {
                  editTextareaRef = el;
                  requestAnimationFrame(() => {
                    el.focus();
                    el.selectionStart = el.value.length;
                    resizeEditTextarea();
                  });
                }}
                class="w-full bg-surface-base border border-accent-primary/50 rounded-lg px-3 py-2 text-text-primary text-sm resize-none focus:outline-none focus:border-accent-primary transition-colors"
                value={editContent()}
                onInput={(e) => {
                  setEditContent(e.currentTarget.value);
                  resizeEditTextarea();
                }}
                onKeyDown={handleEditKeyDown}
                disabled={isSavingEdit()}
                rows={1}
              />
              <div class="text-xs text-text-secondary mt-1">
                {t("chat.message.editHint")}
              </div>
            </div>
          }
        >
          <div
            ref={contentRef}
            class="text-text-primary break-words leading-relaxed prose prose-invert max-w-none"
          >
            <For each={contentBlocks()}>
              {(block) => (
                <Show
                  when={block.type === "code"}
                  fallback={
                    <div
                      // eslint-disable-next-line solid/no-innerhtml -- TextBlock.html is produced by sanitizeHtml() (DOMPurify with PURIFY_CONFIG); see contentBlocks createMemo above
                      innerHTML={(block as TextBlock).html}
                    />
                  }
                >
                  <CodeBlock language={(block as CodeBlockData).language}>
                    {(block as CodeBlockData).code}
                  </CodeBlock>
                </Show>
              )}
            </For>
            <Show when={isEdited()}>
              <span
                class="text-xs text-text-secondary/70 ml-1.5 align-super"
                title={t("chat.message.editedAt", { time: formatTimestamp(props.message.edited_at!) })}
              >
                {t("chat.message.editedBadge")}
              </span>
            </Show>
          </div>
        </Show>

        {/* Rich embeds (bot-authored) */}
        <Show when={props.message.embeds && props.message.embeds.length > 0}>
          <MessageEmbeds embeds={props.message.embeds!} />
        </Show>

        {/* Interactive components (bot-authored) */}
        <Show when={props.message.components && props.message.components.length > 0}>
          <MessageComponents
            messageId={props.message.id}
            rows={props.message.components!}
          />
        </Show>

        {/* Attachments */}
        <Show when={props.message.attachments?.length > 0}>
          <div class="mt-2 flex flex-wrap gap-3">
            <For each={props.message.attachments}>{(attachment) => (
              <div class="group/attachment relative">
                <Show
                  when={isImage(attachment.mime_type)}
                  fallback={
                    <button
                      type="button"
                      class="flex items-center gap-3 px-4 py-3 bg-surface-layer2 rounded-xl hover:bg-surface-highlight transition-all duration-200 border border-white/5 max-w-sm cursor-pointer text-left"
                      onClick={async () => {
                        try {
                          const url = await fetchSignedUrl(attachment.id);
                          await openExternal(url);
                        } catch (err) {
                          console.error("Failed to get signed URL:", err);
                          showToast({
                            type: "error",
                            title: t("chat.message.downloadFailed.title"),
                            message: t("chat.message.downloadFailed.message"),
                            duration: 8000,
                          });
                        }
                      }}
                    >
                      <div class="p-2 bg-surface-base rounded-lg text-accent-primary">
                        <File class="w-6 h-6" />
                      </div>
                      <div class="flex-1 min-w-0">
                        <div class="text-sm font-medium text-text-primary truncate">
                          {attachment.filename}
                        </div>
                        <div class="text-xs text-text-secondary">
                          {formatFileSize(attachment.size)}
                        </div>
                      </div>
                      <Download class="w-4 h-4 text-text-secondary opacity-0 group-hover/attachment:opacity-100 transition-opacity" />
                    </button>
                  }
                >
                  {(() => {
                    const variant = attachment.thumbnail_url
                      ? "thumbnail"
                      : undefined;
                    const [imgSrc, { refetch: refetchImg }] = createResource(
                      () => attachment.id,
                      async (id) => {
                        try {
                          // The original's size only matters for the blob
                          // fallback; a thumbnail is small.
                          return await fetchSignedUrl(
                            id,
                            variant,
                            variant ? undefined : attachment.size,
                          );
                        } catch (err) {
                          console.error("Failed to load image attachment:", id, err);
                          throw err;
                        }
                      },
                    );
                    // A URL that expired while the image waited off-screen:
                    // ask for a fresh one once, never in a loop.
                    let refreshedAfterError = false;
                    const onImgError = () => {
                      if (refreshedAfterError) return;
                      refreshedAfterError = true;
                      invalidateAttachmentUrl(attachment.id, variant);
                      void refetchImg();
                    };

                    return (
                      <div
                        class="relative rounded-xl overflow-hidden border border-white/5 bg-surface-layer2 max-w-md"
                        style={
                          attachment.width && attachment.height
                            ? {
                                "aspect-ratio": `${attachment.width} / ${attachment.height}`,
                                "max-height": "320px",
                              }
                            : { "max-height": "320px" }
                        }
                      >
                        {/* Blurhash placeholder (visible while image loads) */}
                        <Show when={attachment.blurhash}>
                          <BlurhashPlaceholder
                            hash={attachment.blurhash!}
                            width={attachment.width ?? 32}
                            height={attachment.height ?? 32}
                            class="absolute inset-0 w-full h-full"
                          />
                        </Show>

                        {/* Error fallback when signed URL fetch fails */}
                        <Show when={imgSrc.error}>
                          <div class="absolute inset-0 flex items-center justify-center text-text-secondary text-sm px-3 text-center">
                            {isAttachmentTooLarge(imgSrc.error)
                              ? t("chat.message.imageTooLarge")
                              : t("chat.message.imageFailed")}
                          </div>
                        </Show>

                        {/* Actual image — loads signed URL, fades in over placeholder */}
                        <Show when={imgSrc()}>
                          <img
                            src={imgSrc()}
                            alt={attachment.filename}
                            class="relative w-full h-full object-contain block opacity-0 transition-opacity duration-300"
                            loading="lazy"
                            onError={onImgError}
                            onLoad={(e) => {
                              // Loaded: a later expiry may refresh once again.
                              refreshedAfterError = false;
                              (
                                e.target as HTMLImageElement
                              ).classList.remove("opacity-0");
                              (e.target as HTMLImageElement).classList.add(
                                "opacity-100",
                              );
                            }}
                            onClick={async () => {
                              const url = await fetchSignedUrl(attachment.id);
                              setLightboxSrc(url);
                            }}
                            style={{ cursor: "pointer" }}
                          />
                        </Show>
                        <button
                          type="button"
                          class="absolute top-2 right-2 p-1.5 bg-black/50 hover:bg-black/70 rounded-lg text-white opacity-0 group-hover/attachment:opacity-100 transition-opacity backdrop-blur-sm cursor-pointer"
                          title={t("chat.message.downloadOriginal")} aria-label={t("chat.message.downloadOriginal")}
                          onClick={async () => {
                            try {
                              const url = await fetchSignedUrl(attachment.id);
                              await openExternal(url);
                            } catch (err) {
                              console.error("Failed to get signed URL:", err);
                              showToast({
                                type: "error",
                                title: t("chat.message.downloadFailed.title"),
                                message: t("chat.message.downloadFailed.message"),
                                duration: 8000,
                              });
                            }
                          }}
                        >
                          <Download class="w-4 h-4" />
                        </button>
                      </div>
                    );
                  })()}
                </Show>
              </div>
            )}</For>
          </div>
        </Show>

        {/* Reactions */}
        <Show when={hasReactions()}>
          <ReactionBar
            reactions={props.message.reactions!}
            onAddReaction={handleAddReaction}
            onRemoveReaction={handleRemoveReaction}
            guildId={props.guildId}
          />
        </Show>

        {/* Thread indicator (only on top-level messages with replies, not inside ThreadSidebar) */}
        <Show
          when={
            !props.isInsideThread &&
            !props.message.parent_id &&
            props.message.thread_reply_count > 0
          }
        >
          <ThreadIndicator message={props.message} />
        </Show>
      </div>
    </div>
    </Show>
    </Show>
  );
};

/**
 * Format file size in human-readable format.
 */
function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024)
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GB`;
}

/** Renders the global image lightbox overlay. Mount once in MessageList. */
export function MessageImageLightbox() {
  return (
    <Show when={lightboxSrc()}>
      <ImageLightbox
        src={lightboxSrc()!}
        onClose={() => setLightboxSrc(null)}
      />
    </Show>
  );
}

export default MessageItem;
