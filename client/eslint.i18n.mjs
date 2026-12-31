// Files whose UI is fully migrated to t(); user-facing literals are lint errors here.
export const I18N_GUARDED_FILES = [
  "src/i18n/**/*.{ts,tsx}",
  "src/components/layout/ConnectionIndicator.tsx",
  "src/components/settings/LanguageSelect.tsx",
  "src/components/home/DMConversation.tsx",
  "src/components/admin/CreateAccountModal.tsx",
  "src/views/{Login,Register,InviteJoin,NotFound,Main}.tsx",
  // v1.0 login (L2a): sign-in steps, setup links, requests, registration binding.
  "src/views/{AccountRequestView,RecoverAccount,RegistrationBind,SecureAccount,SetupLink}.tsx",
  "src/components/auth/{AuthPageShell,CodeEntry,DialogShell,FullSessionRequiredDialog,ProbationBanner,QrCodeImage,RecoveryCodeInput,RecoveryCodesDisplay,StepUpDialog}.tsx",
  "src/components/auth/login/*.tsx",
  "src/components/security/*.tsx",
  "src/components/settings/security/*.tsx",
  "src/components/settings/MfaSetupModal.tsx",
  "src/components/admin/{AdminRequestsPanel,UserSecurityPanel}.tsx",
  "src/components/auth/{AuthGuard,SessionExpiredModal}.tsx",
  "src/stores/auth.ts",
  "src/components/OnboardingWizard.tsx",
  "src/components/SetupWizard.tsx",
  "src/components/home/{HomeView,HomeSidebar,HomeRightPanel,DMItem,NewMessageModal}.tsx",
  "src/components/home/modules/{UnreadModule,PinsModule,PendingModule,ActiveNowModule}.tsx",
  "src/components/layout/{Sidebar,ServerRail,UserPanel,MobileHeader,FavoritesSection}.tsx",
  "src/components/ui/{StatusPicker,CustomStatusModal}.tsx",
  "src/stores/dms.ts",
  "src/components/channels/{ChannelList,ChannelItem,CategoryHeader}.tsx",
  "src/components/messages/{MessageInput,MessageItem,MessageList,MessageActions,ReactionBar,ThreadIndicator,TypingIndicator,MessageEmbeds}.tsx",
  "src/components/ui/ImageLightbox.tsx",
  "src/stores/{messages,channels}.ts",
  "src/components/voice/{VoiceControls,VoicePanel,VoiceParticipants,VoiceTile,VoiceTileGrid,VoiceChannelView,QualityIndicator,QualityTooltip,MicTestPanel,MicrophoneTest,AudioDeviceSettings}.tsx",
  "src/components/call/CallBanner.tsx",
  "src/components/call/CallOverlay.tsx",
  "src/stores/voice.ts",
  "src/components/settings/{SettingsModal,AccountSettings,AppearanceSettings,AudioSettings,VoiceSettings,NotificationSettings,SessionsSection,SessionList}.tsx",
  "src/components/ui/{Toast,PasswordInput}.tsx",
  "src/stores/websocket/index.ts",
  "src/lib/updater.ts",
  // UX4b: dialogs moved onto the shared dialog building block.
  "src/components/modals/{ReportModal,BlockConfirmModal}.tsx",
  "src/components/ui/{Modal,StatusIndicator,Avatar,CustomStatusModal,KeyboardShortcutsDialog,PopupList}.tsx",
  "src/components/emoji/{EmojiPicker,PositionedEmojiPicker}.tsx",
  "src/components/guilds/{CreateGuildModal,JoinGuildModal,EventsModal,GuildSettingsModal}.tsx",
  "src/components/channels/{CreateChannelModal,ChannelSettingsModal}.tsx",
  "src/components/pages/{CategoryManager,PageAcceptanceModal,AcceptanceManager}.tsx",
  "src/components/layout/{CommandPalette,AppShell,MobileDrawer,LogoutConfirmDialog}.tsx",
  "src/components/social/{FriendsList,AddFriend}.tsx",
  "src/components/search/{SearchPanel,SearchSyntaxHelp,GlobalSearchDialog}.tsx",
  "src/components/layout/SkipLink.tsx",
  "src/components/admin/AdminQuickModal.tsx",
  "src/App.tsx",
];

const MESSAGE = "User-facing text must use t() from @/i18n (see client/src/AGENTS.md).";

const TAURI_MESSAGE = "Use isTauri() from @/lib/tauri/common (contract C6).";

// Tauri detection goes through isTauri() only; the global is absent when
// withGlobalTauri is false, so a hand-rolled check silently means "browser".
export const TAURI_DETECTION_SELECTORS = [
  { selector: "Literal[value='__TAURI__']", message: TAURI_MESSAGE },
  { selector: "MemberExpression[property.name='__TAURI__']", message: TAURI_MESSAGE },
];

// Direct-child chains only, so t("...") arguments and class={x ? "a" : "b"}
// never match: the container must sit in JSX children or in a text attribute.
// `parent` is the selector for the container's parent / ancestor chain.
const TEXT = "/[A-Za-z]/";
// Wrapper nodes that pass text through: ternaries, `||`/`??`/`&&`, and `+` concatenation.
// Up to three nested wrappers deep, e.g. `a ? "x: " + e : "y"`.
const WRAPPER = ":matches(ConditionalExpression, LogicalExpression, BinaryExpression[operator='+'])";
const textLiterals = (prefix, literalFilter = "") => {
  const out = [];
  for (let depth = 0; depth <= 3; depth++) {
    const chain = `${prefix}${` > ${WRAPPER}`.repeat(depth)}`;
    out.push(`${chain} > Literal[value=${TEXT}]${literalFilter}`);
    out.push(`${chain} > TemplateLiteral > TemplateElement[value.raw=${TEXT}]`);
  }
  return out;
};
const KEY_SHAPE = "/^[a-z][a-zA-Z0-9]*(\\.[a-zA-Z0-9]+)+$/";
const TOAST_PROP =
  "CallExpression[callee.name='showToast'] > ObjectExpression > Property[key.name=/^(title|message)$/]";
const SETTER_CALL = "CallExpression[callee.name=/^set\\w*(Error|Message)$/]";
const CHILD_CONTAINER = ":matches(JSXElement, JSXFragment) > JSXExpressionContainer";
const ATTR_CONTAINER =
  "JSXAttribute[name.name=/^(placeholder|title|aria-label|aria-description|alt|label)$/] > JSXExpressionContainer";

// A file-specific no-restricted-syntax block replaces the global one, so the
// Tauri detection ban is repeated here.
export const I18N_SELECTORS = [
  ...[
    ...textLiterals(CHILD_CONTAINER),
    ...textLiterals(ATTR_CONTAINER),
    ...textLiterals(TOAST_PROP),
    // setError("auth.some.key") passes a MessageKey, not text: key-shaped literals are fine.
    ...textLiterals(SETTER_CALL, `:not([value=${KEY_SHAPE}])`),
  ].map((selector) => ({ selector, message: MESSAGE })),
  {
    selector: `${CHILD_CONTAINER} > Literal[value=' ']`,
    message: 'Don\'t join sentence fragments with {" "}; use one whole-sentence key.',
  },
  ...TAURI_DETECTION_SELECTORS,
  { selector: "JSXText[value=/[A-Za-z]/]", message: MESSAGE },
  {
    selector: "JSXAttribute[name.name=/^(placeholder|title|aria-label|aria-description|alt|label)$/] > Literal",
    message: MESSAGE,
  },
];
