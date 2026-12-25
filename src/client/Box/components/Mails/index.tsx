import {
  useCallback,
  useState,
  useContext,
  useEffect,
  useMemo,
  useRef,
  Dispatch,
  ReactNode,
  SetStateAction
} from "react";
import { useQuery, useQueryClient } from "react-query";
import { useLocation, useNavigate, useParams } from "react-router-dom";
import { marked } from "marked";
import {
  MailHeaderData,
  AccountsGetResponse,
  MarkMailPostBody,
  MarkMailPostResponse,
  SearchGetResponse,
  MailDeleteResponse,
  SpamMarkPostBody,
  SpamMarkPostResponse
} from "client/common";

import {
  MailHeader,
  SkeletonMail,
  KebabIcon,
  NewTabIcon,
  ReplyIcon,
  ShareIcon,
  TrashIcon,
  EmptyStarIcon,
  SolidStarIcon,
  RobotIcon,
  BanIcon,
  CircleCheckIcon,
  CloseIcon,
  MailOpenIcon,
  SearchBox
} from "./components";

import {
  Context,
  Category,
  Density,
  QueryCache,
  call,
  isSentMail,
  canMarkSpam,
  useIsOnline,
  revalidateOnMountPolicy,
  formatDataAge,
  isShowingStaleData,
  useFeedback,
  useResolvedTheme,
  defaultDomainOf
} from "client";
import {
  AccountsCache,
  accountsQueryUrl,
  fetchAccounts
} from "client/Box/components/Accounts";
import { UNIFIED_LIST_PREFIX, getMailsQueryUrl } from "./mailsQuery";
import {
  fetchList,
  fetchNextListPage,
  hasNextListPage,
  listCountInAccounts
} from "./listPages";

/** Rows kept loaded beyond the ones on screen: three scroll steps of eight. */
const PREFETCH_ROWS = 24;
import { emptyFolderState } from "./emptyState";
import { fillLandingText } from "./gettingStarted";
import {
  Conversation,
  conversationSenders,
  groupConversations,
  ownAddressesFor
} from "./conversations";
import { openMailInNewTab, useStartReply } from "./mailActions";
import { FROM_LIST_STATE, mailPagePath, openedFromList } from "./mailPage";
import {
  UNDO_WINDOW_MS,
  cancelDelete,
  scheduleDelete,
  withoutPendingDeletes
} from "./pendingDeletes";
import { trackMarkRead, withPendingReads } from "./pendingReads";
import {
  bulkState,
  deletedMessage,
  rowKey,
  selectRange,
  selectedRows,
  selectionLabel,
  toggleKey
} from "./selection";
import {
  accountCountForCategory,
  accountForMail,
  allAccountsCount,
  bucketsForMail,
  evictAccountFromCategory,
  updateAccountInBuckets,
  withoutUnreadMail
} from "./accountsBucket";

import {
  restoreCaches,
  snapshotCaches,
  threadQueryUrl,
  updateMailInCaches
} from "../Thread/threadState";
import { isPageEscape } from "../../pageEscape";

import "./index.scss";

// The landing page: what Mail is and what it can do, shown until an account
// or folder is picked. Its examples name the reader's own domain, the one the
// header shows.
const GettingStarted = () => {
  const { domains, userInfo, domainName } = useContext(Context);
  const queryUrl = "/text/getting_started.md";

  const fetchMessage = () => call.text(queryUrl);

  const query = useQuery<string>(queryUrl, fetchMessage);

  const domain = defaultDomainOf(domains ?? [], userInfo?.username, domainName);
  const __html = query.data ? marked(fillLandingText(query.data, domain)) : "";

  return (
    <div className="getting_started">
      <div dangerouslySetInnerHTML={{ __html }} />
    </div>
  );
};

export class MailsCache extends QueryCache<MailHeaderData[]> {
  constructor(account: string, category: Category, allAccounts = false) {
    super(getMailsQueryUrl(account, category, allAccounts));
  }
}

/** The folders the unified "All accounts" view lists, each its own cache. */
const unifiedFolders = [
  Category.AllMails,
  Category.SavedMails,
  Category.SentMails,
  Category.SpamMails
];

// List header (design doc §5): the current folder with the selected
// account's count from the accounts buckets. The count is per-account — the
// same doc_count / unread_doc_count the sidebar already carries — not the
// loaded page size. Its Select button starts select mode, where the bulk bar
// below takes its place.
const ListHeader = ({
  countLabel,
  onSelect
}: {
  countLabel: string;
  onSelect?: () => void;
}) => (
  <div className="list-header">
    <div className="list-header-count">{countLabel}</div>
    {onSelect ? (
      <button type="button" className="list-header-button" onClick={onSelect}>
        Select
      </button>
    ) : null}
  </div>
);

/** One labelled action in the bulk bar; the label hides on a phone. */
const BulkAction = ({
  label,
  title,
  disabled,
  onClick,
  children
}: {
  label: string;
  /** The tooltip, when it says more than the label (offline). */
  title?: string;
  disabled: boolean;
  onClick: () => void;
  children: ReactNode;
}) => (
  <button
    type="button"
    className="bulk-action"
    title={title ?? label}
    aria-label={label}
    disabled={disabled}
    onClick={onClick}
  >
    {children}
    <span className="bulk-action-label">{label}</span>
  </button>
);

/**
 * Select mode's bar, in the list header's place and pinned to the top of the
 * list while it scrolls: pick all or none, and act on the picked rows.
 */
const BulkBar = ({
  rows,
  picked,
  category,
  actions,
  onPickAll,
  onPickNone,
  onDone
}: {
  /** The rows on screen, which "select all" picks. */
  rows: Conversation[];
  picked: Conversation[];
  category: Category;
  actions: ConversationActions;
  onPickAll: () => void;
  onPickNone: () => void;
  onDone: () => void;
}) => {
  const { isOnline } = useIsOnline();
  const state = bulkState(picked, category);
  const allPicked = rows.length > 0 && picked.length === rows.length;
  const somePicked = picked.length > 0 && !allPicked;
  const pickAllRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (pickAllRef.current) pickAllRef.current.indeterminate = somePicked;
  }, [somePicked]);

  const none = picked.length === 0;
  const offlineTitle = isOnline
    ? undefined
    : "You're offline — reconnect to make changes";
  const isSpamView = category === Category.SpamMails;

  return (
    <div
      className="list-header bulk-bar"
      role="toolbar"
      aria-label="Selected mail"
    >
      <input
        ref={pickAllRef}
        type="checkbox"
        className="row-select"
        checked={allPicked}
        aria-label={allPicked ? "Select none" : "Select all"}
        onChange={() => (allPicked ? onPickNone() : onPickAll())}
      />
      <div className="list-header-count" aria-live="polite">
        {selectionLabel(picked.length)}
      </div>
      <div className="bulk-actions">
        <BulkAction
          label="Mark read"
          title={offlineTitle}
          disabled={!isOnline || !state.anyUnread}
          onClick={() => actions.markRead(picked)}
        >
          <MailOpenIcon />
        </BulkAction>
        <BulkAction
          label={state.allSaved ? "Unsave" : "Save"}
          title={offlineTitle}
          disabled={!isOnline || none}
          onClick={() => actions.setSaved(picked, !state.allSaved)}
        >
          {state.allSaved ? <SolidStarIcon className="star" /> : <EmptyStarIcon />}
        </BulkAction>
        {/* Sent mail never goes to spam, so its folder has no spam action. */}
        {category !== Category.SentMails ? (
          <BulkAction
            label={isSpamView ? "Not spam" : "Spam"}
            title={offlineTitle}
            disabled={!isOnline || !state.canToggleSpam}
            onClick={() => {
              actions.toggleSpam(picked);
              onPickNone();
            }}
          >
            {isSpamView ? <CircleCheckIcon /> : <BanIcon />}
          </BulkAction>
        ) : null}
        <BulkAction
          label="Delete"
          title={offlineTitle}
          disabled={!isOnline || none}
          onClick={() => {
            actions.trash(picked);
            onPickNone();
          }}
        >
          <TrashIcon />
        </BulkAction>
      </div>
      <button type="button" className="list-header-button" onClick={onDone}>
        Done
      </button>
    </div>
  );
};

/**
 * One icon button in a row's action box. A real <button> with a spoken
 * label, so the row's actions are reachable and operable from the keyboard.
 * Clicks stop at the button: the row behind it opens the mail on click.
 */
const RowAction = ({
  label,
  onClick,
  disabled,
  autoFocus,
  ariaHasPopup,
  children
}: {
  label: string;
  onClick: () => void;
  disabled?: boolean;
  autoFocus?: boolean;
  ariaHasPopup?: boolean;
  children: ReactNode;
}) => (
  <button
    type="button"
    className={"iconBox cursor" + (disabled ? " disabled" : "")}
    title={label}
    aria-label={label}
    aria-disabled={disabled || undefined}
    aria-haspopup={ariaHasPopup || undefined}
    autoFocus={autoFocus}
    onClick={(e) => {
      e.stopPropagation();
      onClick();
    }}
    onTouchStart={(e) => e.stopPropagation()}
  >
    {children}
  </button>
);

/**
 * What a row's controls do. The list owns these so a row's own buttons and
 * the select mode's bulk bar take the same path for one row or many.
 */
interface ConversationActions {
  /** Marks every unread message of the rows read; a no-op offline. */
  markRead: (rows: Conversation[]) => void;
  /** Deletes every message of the rows under one Undo window. */
  trash: (rows: Conversation[]) => void;
  /**
   * Saving saves an unsaved row's newest message; unsaving unsaves every
   * saved message of a saved row. Rows already that way are left alone.
   */
  setSaved: (rows: Conversation[], save: boolean) => void;
  /** Moves the rows' messages to spam, or out of it in the spam view. */
  toggleSpam: (rows: Conversation[]) => void;
}

interface RenderedMailProps {
  /** The row's conversation; `mail` is its newest message. */
  conversation: Conversation;
  /** The row's sender line, e.g. "Alice, me". */
  senders: string;
  actions: ConversationActions;
  selectedCategory: Category;
  openedKebab: string;
  setOpenedKebab: Dispatch<SetStateAction<string>>;
  density: Density;
  isSent: boolean;
  /** Select mode: a click picks the row instead of opening it. */
  isSelecting: boolean;
  isSelected: boolean;
  /** Picks or drops the row; `extend` picks the run from the last one. */
  onToggleSelected: (extend: boolean) => void;
}

const RenderedMail = ({
  conversation,
  senders,
  actions,
  selectedCategory,
  openedKebab,
  setOpenedKebab,
  density,
  isSent,
  isSelecting,
  isSelected,
  onToggleSelected
}: RenderedMailProps) => {
  const mail = conversation.latest;
  const mails = conversation.mails;
  const { theme = "system" } = useContext(Context);
  const resolvedTheme = useResolvedTheme(theme);

  const [isSummaryOpen, setIsSummaryOpen] = useState(false);

  const { isOnline } = useIsOnline();

  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const location = useLocation();
  const startReply = useStartReply();

  // The mail open beside the list (the reading pane on wide screens) marks
  // its conversation's row.
  const { mailId: openMailId } = useParams<{ mailId?: string }>();
  const isOpen = !!openMailId && mails.some((m) => m.id === openMailId);

  const onClickOpenInNewTab = () =>
    openMailInNewTab(queryClient, mail.id, resolvedTheme).catch(console.error);

  // A row opens its newest message's page, with the whole conversation.
  // Auto-mark-read is a side effect of opening, not a user-clicked control,
  // so it is skipped offline rather than shown disabled; the page still
  // opens and renders cached data.
  const onClickMailcard = () => {
    actions.markRead([conversation]);
    // With a mail already open beside the list, the next one takes its
    // place rather than stacking up: closing the pane returns to the list
    // in one step, however many rows were read.
    if (openMailId) {
      navigate(mailPagePath(mail.id), {
        replace: true,
        state: location.state
      });
    } else navigate(mailPagePath(mail.id), { state: FROM_LIST_STATE });
  };

  const onClickRow = (e?: { shiftKey?: boolean }) => {
    if (isSelecting) onToggleSelected(!!e?.shiftKey);
    else onClickMailcard();
  };

  const onClickReply = () => {
    startReply(mail, "reply").catch(console.error);
  };

  const onClickShare = () => {
    startReply(mail, "forward").catch(console.error);
  };

  const onClickTrash = () => actions.trash([conversation]);

  const onClickStar = () => actions.setSaved([conversation], !conversation.saved);

  const isSpamView = selectedCategory === Category.SpamMails;
  const canToggleSpam = mails.some((m) => canMarkSpam(m, selectedCategory));

  const onClickSpam = () => actions.toggleSpam([conversation]);

  const onClickRobot = () => {
    setIsSummaryOpen((v) => !v);
  };

  const classes = ["mailcard"];

  if (conversation.unread) classes.push("unread");
  if (conversation.saved) classes.push("star");
  if (isSelected) classes.push("selected");
  if (isOpen) classes.push("open");

  let searchHighlight;

  if ("highlight" in mail && mail.highlight) {
    searchHighlight = Object.values(mail.highlight).map((e, index) => {
      // Sanitize ts_headline output: escape all HTML, then allow only <em>/<\/em>
      // which are the StartSel/StopSel delimiters set server-side in the ts_headline call
      const sanitize = (fragment: string) =>
        fragment
          .replace(/&/g, "&amp;")
          .replace(/</g, "&lt;")
          .replace(/>/g, "&gt;")
          .replace(/&lt;em&gt;/g, "<em>")
          .replace(/&lt;\/em&gt;/g, "</em>");
      const __html = "..." + e.map(sanitize).join("... ...") + "...";
      return (
        <div key={`highlight_${index}`} dangerouslySetInnerHTML={{ __html }} />
      );
    });
  }

  const isKebabOpen = openedKebab === mail.id;

  // Mutating controls (save, delete) are disabled while offline; the handlers
  // also early-return as a backstop against a stray click.
  const offlineTitle = isOnline
    ? undefined
    : "You're offline — reconnect to make changes";

  const summary = ("insight" in mail ? mail.insight?.summary : undefined)?.map(
    (e, i) => {
      return <li key={`summary_${mail.id}_${i}`}>{e}</li>;
    }
  );

  const actionItems = (
    "insight" in mail ? mail.insight?.action_items : undefined
  )?.map((e, i) => {
    return <li key={`action_items_${mail.id}_${i}`}>{e}</li>;
  });

  return (
    <blockquote
      key={mail.id}
      className={classes.join(" ")}
      onMouseLeave={() => setOpenedKebab("")}
    >
      {isSelecting ? (
        <input
          type="checkbox"
          className="row-select"
          checked={isSelected}
          aria-label={`Select ${mail.subject || "(No Subject)"}`}
          // The row behind the box picks it too; the box handles its own
          // click (with Shift for a run) and stops it there.
          onClick={(e) => {
            e.stopPropagation();
            onToggleSelected(e.shiftKey);
          }}
          onChange={() => {}}
        />
      ) : null}
      <MailHeader
        mail={mail}
        density={density}
        isSent={isSent}
        senders={senders}
        count={mails.length}
        unread={conversation.unread}
        current={isOpen}
        onClick={onClickRow}
        onMouseLeave={() => setOpenedKebab("")}
      />
      {isSummaryOpen && (
        <div className="insight">
          {!!summary?.length && (
            <div className="summary">
              <ul>{summary}</ul>
            </div>
          )}
          {!!actionItems?.length && (
            <div className="actionItem">
              <ul>{actionItems}</ul>
            </div>
          )}
        </div>
      )}
      {searchHighlight ? (
        <div className="search_highlight">{searchHighlight}</div>
      ) : null}
      {isSelecting ? (
        // Select mode keeps the saved mark but not the row's own menu: the
        // bulk bar above the list acts on the picked rows instead.
        conversation.saved ? (
          <div className="actionBox saved">
            <span className="iconBox saved-mark" title="Saved">
              <SolidStarIcon className="star" />
            </span>
          </div>
        ) : null
      ) : (
        <div
          className={
            "actionBox" +
            (isKebabOpen ? " open" : "") +
            (conversation.saved ? " saved" : "")
          }
        >
          {isKebabOpen ? (
            <div
              className="kebab-menu"
              role="toolbar"
              aria-label="Message actions"
              onKeyDown={(e) => {
                // Escape closes the menu and hands focus back to the row.
                if (e.key !== "Escape") return;
                e.stopPropagation();
                setOpenedKebab("");
              }}
            >
              <RowAction
                label={offlineTitle ?? (conversation.saved ? "Unsave" : "Save")}
                disabled={!isOnline}
                onClick={onClickStar}
                autoFocus
              >
                {conversation.saved ? (
                  <SolidStarIcon className="star" />
                ) : (
                  <EmptyStarIcon />
                )}
              </RowAction>
              <RowAction
                label="Open in new tab"
                onClick={onClickOpenInNewTab}
              >
                <NewTabIcon />
              </RowAction>
              <RowAction label="Reply" onClick={onClickReply}>
                <ReplyIcon />
              </RowAction>
              <RowAction label="Forward" onClick={onClickShare}>
                <ShareIcon />
              </RowAction>
              {canToggleSpam ? (
                <RowAction
                  label={
                    offlineTitle ?? (isSpamView ? "Not spam" : "Mark as spam")
                  }
                  disabled={!isOnline}
                  onClick={onClickSpam}
                >
                  {isSpamView ? <CircleCheckIcon /> : <BanIcon />}
                </RowAction>
              ) : null}
              <RowAction
                label={offlineTitle ?? "Delete"}
                disabled={!isOnline}
                onClick={onClickTrash}
              >
                <TrashIcon />
              </RowAction>
              <RowAction
                label="Close menu"
                onClick={() => setOpenedKebab("")}
              >
                <CloseIcon />
              </RowAction>
            </div>
          ) : (
            <>
              {summary?.length || actionItems?.length ? (
                <RowAction
                  label={isSummaryOpen ? "Hide summary" : "Show summary"}
                  onClick={onClickRobot}
                >
                  <RobotIcon />
                </RowAction>
              ) : null}
              {conversation.saved ? (
                <RowAction
                  label={offlineTitle ?? "Unsave"}
                  disabled={!isOnline}
                  onClick={onClickStar}
                >
                  <SolidStarIcon className="star" />
                </RowAction>
              ) : null}
              <RowAction
                label="More actions"
                ariaHasPopup
                onClick={() => setOpenedKebab(mail.id)}
              >
                <KebabIcon />
              </RowAction>
            </>
          )}
        </div>
      )}
    </blockquote>
  );
};

const RenderedMails = ({
  page,
  loadMoreIfShort,
  account: accountProp,
  category: categoryProp
}: {
  page: number;
  /** Shows the next page when the rendered list doesn't fill the column. */
  loadMoreIfShort: () => void;
  /**
   * The account and folder to list, defaulting to the selected ones. The
   * search pre-search state passes the parked account and folder here so
   * the list — not the landing page — shows while the search term is
   * empty (design doc §9). Every query, cache, and handler below uses
   * these two, never the context values directly.
   */
  account?: string;
  category?: Category;
}) => {
  const {
    setSelectedAccount,
    selectedAccount: contextAccount,
    selectedCategory: contextCategory,
    isAllAccounts: contextAllAccounts,
    domains = [],
    density,
    isWriterOpen,
    isSettingsOpen,
    isAccountsOpen
  } = useContext(Context);
  const selectedAccount = accountProp ?? contextAccount;
  const selectedCategory = categoryProp ?? contextCategory;
  // The unified view is any folder across every account; entering search
  // keeps the flag but the search branch owns the URL there.
  const unified =
    !!contextAllAccounts && selectedCategory !== Category.Search;

  const [openedKebab, setOpenedKebab] = useState("");

  const queryClient = useQueryClient();
  const { isOnline } = useIsOnline();
  const { showToast } = useFeedback();

  // Select mode (the list header's Select button): every row shows a
  // checkbox, a click on a row picks it instead of opening it, and the bulk
  // bar acts on the picked rows. Rows are kept by key, so a row that leaves
  // the list (deleted, moved to spam) simply drops out of the selection.
  const [isSelecting, setIsSelecting] = useState(false);
  const [pickedKeys, setPickedKeys] = useState<Set<string>>(() => new Set());
  // The row the last plain click picked or dropped: a shift-click extends
  // from it.
  const lastPicked = useRef<number | null>(null);

  const stopSelecting = useCallback(() => {
    setIsSelecting(false);
    setPickedKeys(new Set());
    lastPicked.current = null;
  }, []);

  // Escape leaves select mode wherever focus is: the Select button that
  // started it is gone, so focus is often on the page itself. It listens on
  // the document, ahead of the reading pane's window listener, so a mail
  // open beside the list stays open; a row's open menu stops it first.
  const overlayOpen = !!(isWriterOpen || isSettingsOpen || isAccountsOpen);
  useEffect(() => {
    if (!isSelecting) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (!isPageEscape(e, overlayOpen)) return;
      e.preventDefault();
      stopSelecting();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [isSelecting, overlayOpen, stopSelecting]);

  // The mail open beside the list (the reading pane on wide screens).
  const navigate = useNavigate();
  const location = useLocation();
  const { mailId: openMailId } = useParams<{ mailId?: string }>();

  const accountsCache = new AccountsCache();

  // Subscribe to the sidebar's accounts query without fetching: the header
  // count re-renders when the accounts data changes (including optimistic
  // mark-read edits), and never triggers its own request.
  const accountsQuery = useQuery<AccountsGetResponse>(
    accountsQueryUrl,
    fetchAccounts,
    { enabled: false }
  );

  const containerClass =
    "mails_container" +
    (density === "compact" ? " compact" : "") +
    (isSelecting ? " selecting" : "");

  const touchStartHandler = () => setOpenedKebab("");

  useEffect(() => {
    window.addEventListener("touchstart", touchStartHandler);
    return () => {
      window.removeEventListener("touchstart", touchStartHandler);
    };
  }, []);

  const queryUrl = getMailsQueryUrl(selectedAccount, selectedCategory, unified);

  const isSearch = selectedCategory === Category.Search;

  const getMails = () =>
    withPendingReads(async () => {
      if (!isSearch) {
        return fetchList(queryUrl, () => {
          const accounts = accountsCache.get();
          return accounts
            ? listCountInAccounts(accounts, selectedAccount, selectedCategory, unified)
            : undefined;
        });
      }
      const { status, body, message } = await call.get<SearchGetResponse>(queryUrl);
      if (status === "success") {
        return withoutPendingDeletes(
          body?.map((d) => new MailHeaderData(d)) || []
        );
      } else throw new Error(message);
    });
  const query = useQuery<MailHeaderData[]>(queryUrl, getMails, {
    refetchOnMount: revalidateOnMountPolicy(queryUrl)
  });

  // A folder lists conversations, one row each; search lists the matching
  // messages themselves, each with its own highlight.
  const rows = useMemo(() => {
    const mails = Array.isArray(query.data) ? query.data : [];
    if (selectedCategory === Category.Search) {
      return mails.map((mail) => ({
        latest: mail,
        mails: [mail],
        unread: !mail.read,
        saved: mail.saved
      }));
    }
    return groupConversations(mails, ownAddressesFor(domains));
  }, [query.data, selectedCategory, domains]);

  const pageSize = 4 + 8 * page;
  const hasNextPage = !isSearch && hasNextListPage(queryUrl);
  const hasMore = rows.length > pageSize || hasNextPage;

  // Keep a few screens of rows loaded past the ones shown, so scrolling
  // reaches loaded rows rather than a spinner.
  useEffect(() => {
    if (!hasNextPage || rows.length - pageSize > PREFETCH_ROWS) return;
    fetchNextListPage(queryUrl).catch(() => undefined);
  }, [hasNextPage, rows.length, pageSize, queryUrl]);
  // A list shorter than the column never scrolls, so the scroll handler alone
  // would never show the rest on a tall screen. Compact rows shrink the list
  // without changing how many rows it shows, so density re-runs the check too.
  useEffect(() => {
    if (!hasMore) return;
    loadMoreIfShort();
    window.addEventListener("resize", loadMoreIfShort);
    return () => window.removeEventListener("resize", loadMoreIfShort);
  }, [hasMore, pageSize, density, loadMoreIfShort]);

  // Another account, folder or search term is another list: select mode
  // and its picks belong to the one they were made in.
  useEffect(stopSelecting, [queryUrl, stopSelecting]);

  if (query.isLoading) {
    return (
      <div className={containerClass}>
        <SkeletonMail />
        <SkeletonMail />
        <SkeletonMail />
      </div>
    );
  }

  // react-query v3's `error` action keeps `data`, so a failed revalidation
  // leaves the IndexedDB-seeded list intact — fall back to it instead of
  // blanking the pane, and only show the error screen when there is nothing to
  // fall back on. The retained list is labelled by staleNotice below.
  if (query.error && !query.data) {
    return (
      <div className={containerClass + " error"}>Mails List Request Failed</div>
    );
  }

  const requestDeleteMail = (mail: MailHeaderData) => {
    return call.delete<MailDeleteResponse>(`/api/mails/${mail.id}`);
  };

  const requestMarkSpam = (mail: MailHeaderData, isSpam: boolean) => {
    type Response = SpamMarkPostResponse;
    type Body = SpamMarkPostBody;
    const body: Body = { mail_id: mail.id, is_spam: isSpam };
    return call.post<Response, Body>("/api/mails/spam/mark", body);
  };

  const requestMarkRead = async (mail: MailHeaderData) => {
    type Response = MarkMailPostResponse;
    type Body = MarkMailPostBody;
    const body: Body = { mail_id: mail.id, read: true };
    return call.post<Response, Body>("/api/mails/mark", body);
  };

  const requestMarkSaved = (mail: MailHeaderData, save: boolean) => {
    type Response = MarkMailPostResponse;
    type Body = MarkMailPostBody;
    const body: Body = { mail_id: mail.id, save };
    return call.post<Response, Body>("/api/mails/mark", body);
  };

  const removeAccountFromQueryData = () => {
    accountsCache.set((oldData) => {
      if (!oldData) return oldData;
      return evictAccountFromCategory(
        oldData,
        selectedCategory,
        selectedAccount
      );
    });
  };

  const markReadInQueryData = (mail: MailHeaderData) => {
    const mailId = mail.id;
    // In the unified view the mail belongs to its own account, not the
    // parked selection — the per-account caches and the bucket edit land
    // there, and the unified cache gets the same edit below.
    const mailAccount =
      accountForMail(mail, accountsQuery.data, selectedCategory) ??
      selectedAccount;

    Object.values(Category).forEach((e) => {
      const mailsCache = new MailsCache(mailAccount, e);

      mailsCache.set((oldData) => {
        if (!oldData) return oldData;

        const newData = [...oldData];
        const foundIndex = newData.findIndex((e) => e.id === mailId);
        if (foundIndex !== -1) {
          newData[foundIndex] = new MailHeaderData({
            ...newData[foundIndex],
            read: true
          });
        }

        return newData;
      });
    });

    // Every unified folder's cache gets the same edit: the mail may be
    // listed in more than one of them.
    unifiedFolders.forEach((e) => {
      new MailsCache(mailAccount, e, true).set((oldData) => {
        if (!oldData) return oldData;

        const newData = [...oldData];
        const foundIndex = newData.findIndex((e) => e.id === mailId);
        if (foundIndex !== -1) {
          // Copy, don't mutate in place.
          newData[foundIndex] = new MailHeaderData({
            ...newData[foundIndex],
            read: true
          });
        }

        return newData;
      });
    });

    accountsCache.set((oldData) => {
      if (!oldData) return oldData;
      return withoutUnreadMail(
        updateAccountInBuckets(
          oldData,
          bucketsForMail(selectedCategory, mail, mailAccount),
          mailAccount,
          ({ unread_doc_count }) => ({
            unread_doc_count: unread_doc_count ? unread_doc_count - 1 : 0
          })
        ),
        mail,
        selectedCategory,
        mailAccount
      );
    });
  };

  const markSavedInQueryData = (mail: MailHeaderData, save: boolean) => {
    const mailId = mail.id;
    // Saved never lists spam, starred or not: a star in Spam flips the row's
    // star and leaves the Saved lists alone.
    const isSpam = selectedCategory === Category.SpamMails || !!mail.spam;
    const mailAccount =
      accountForMail(mail, accountsQuery.data, selectedCategory) ??
      selectedAccount;
    accountsCache.set((oldData) => {
      if (!oldData) return oldData;
      return updateAccountInBuckets(
        oldData,
        bucketsForMail(selectedCategory, mail, mailAccount),
        mailAccount,
        ({ saved_doc_count }) => ({
          saved_doc_count: save ? saved_doc_count + 1 : saved_doc_count - 1
        })
      );
    });

    Object.values(Category).forEach((e) => {
      const mailsCache = new MailsCache(mailAccount, e);

      mailsCache.set((oldData) => {
        if (!oldData) return oldData;
        const newData = [...oldData];
        const foundIndex = newData.findIndex((e) => e.id === mailId);
        if (foundIndex !== -1) {
          newData[foundIndex] = new MailHeaderData({
            ...newData[foundIndex],
            saved: save
          });
        }
        if (e === Category.SavedMails) {
          if (!save && foundIndex !== -1) newData.splice(foundIndex, 1);
          else if (save && foundIndex === -1 && !isSpam) {
            let i = 0;
            while (new Date(newData[i]?.date) > new Date(mail.date)) i++;
            newData.splice(
              i,
              0,
              new MailHeaderData({ ...mail, saved: save })
            );
          }
        }

        return newData;
      });
    });

    // The unified folders the same way: a save flips the star, and the
    // unified Saved list gains or loses the row like the per-account one.
    unifiedFolders.forEach((e) => {
      new MailsCache(mailAccount, e, true).set((oldData) => {
        if (!oldData) return oldData;
        const newData = [...oldData];
        const foundIndex = newData.findIndex((e) => e.id === mailId);
        if (foundIndex !== -1) {
          // Copy, don't mutate in place.
          newData[foundIndex] = new MailHeaderData({
            ...newData[foundIndex],
            saved: save
          });
        }
        if (e === Category.SavedMails) {
          if (!save && foundIndex !== -1) newData.splice(foundIndex, 1);
          else if (save && foundIndex === -1 && !isSpam) {
            let i = 0;
            while (new Date(newData[i]?.date) > new Date(mail.date)) i++;
            newData.splice(i, 0, new MailHeaderData({ ...mail, saved: save }));
          }
        }
        return newData;
      });
    });

    // And everywhere else the row shows: the reading pane's conversation,
    // search, the other accounts' lists.
    updateMailInCaches(queryClient, mailId, (m) =>
      m.saved === save ? m : new MailHeaderData({ ...m, saved: save })
    );
  };

  // The account a mail in this list belongs to. In the unified view that is
  // the mail's own account, not the parked selection; everywhere else the
  // derivation finds the selected account (or falls back to it when the row
  // carries no recipient naming an account, e.g. from an older cache).
  const resolveMailAccount = (mail: MailHeaderData) =>
    accountForMail(mail, accountsQuery.data, selectedCategory) ??
    selectedAccount;

  // Takes the messages out of the cached list and their counts out of the
  // accounts payload.
  const removeFromList = (removed: MailHeaderData[]) => {
    const ids = new Set(removed.map((m) => m.id));
    closeOpenMailIfRemoved(ids);
    accountsCache.set((oldData) => {
      if (!oldData) return oldData;
      return removed.reduce((oldData, mail) => {
        const mailAccount = resolveMailAccount(mail);
        return withoutUnreadMail(
          updateAccountInBuckets(
            oldData,
            bucketsForMail(selectedCategory, mail, mailAccount),
            mailAccount,
            ({ doc_count, unread_doc_count }) => ({
              doc_count: doc_count - 1,
              unread_doc_count:
                !mail.read && unread_doc_count
                  ? unread_doc_count - 1
                  : unread_doc_count
            })
          ),
          mail,
          selectedCategory,
          mailAccount
        );
      }, oldData);
    });
    // The unified cache is the list itself, whatever account the row came
    // from; the per-account cache is the parked account's only in the
    // single-account views.
    new MailsCache(selectedAccount, selectedCategory, unified).set(
      (oldData) => {
        if (!oldData) return oldData;
        const newData = oldData.filter((m) => !ids.has(m.id));
        // Emptying the unified list means every account is empty here, not
        // that the parked account left its bucket — never evict it.
        if (!newData.length && !unified) removeAccountFromQueryData();
        return newData;
      }
    );
    // The other lists the rows were cached in: the other unified folders
    // (Saved holds received and sent mail alike) and the per-account ones.
    // Unified lists are not refetched on mount, so a row left there would
    // stay until the next full refresh.
    ids.forEach((id) => updateMailInCaches(queryClient, id, () => null));
  };

  // A row taken out of the list takes the reading pane beside it with it:
  // the pane would go on showing, and acting on, a mail the list no longer
  // has. Close it the way its Close button does.
  const closeOpenMailIfRemoved = (ids: Set<string>) => {
    if (!openMailId) return;
    const openThread = queryClient.getQueryData<MailHeaderData[]>(
      threadQueryUrl(openMailId)
    );
    const isRemoved =
      ids.has(openMailId) || !!openThread?.some((m) => ids.has(m.id));
    if (!isRemoved) return;
    if (openedFromList(location.state)) navigate(-1);
    else navigate("/", { replace: true });
  };

  const actions: ConversationActions = {
    markRead: (rows) => {
      if (!isOnline) return;
      rows
        .flatMap((row) => row.mails)
        .filter((m) => !m.read)
        .forEach((m) => {
          trackMarkRead(m.id, requestMarkRead(m));
          // No direct `m.read` edit: markReadInQueryData already copy-replaces the row with read: true.
          markReadInQueryData(m);
        });
    },

    trash: (rows) => {
      if (!isOnline || !rows.length) return;
      const mails = rows.flatMap((row) => row.mails);

      // Snapshot the caches so Undo can put the rows back exactly where
      // they were, in every list they left.
      const before = snapshotCaches(queryClient);

      removeFromList(mails);

      // No confirm: the delete waits out the undo window instead, so a slip
      // costs one tap on Undo rather than the mail.
      mails.forEach((m) =>
        scheduleDelete(m.id, () => {
          requestDeleteMail(m).finally(() => {
            queryClient.invalidateQueries(accountsCache.key);
          });
        })
      );

      showToast({
        message: deletedMessage(rows, selectedCategory),
        duration: UNDO_WINDOW_MS,
        action: {
          label: "Undo",
          onClick: () => {
            const cancelled = mails.map((m) => cancelDelete(m.id));
            if (!cancelled.some(Boolean)) return;
            restoreCaches(queryClient, before);
          }
        }
      });
    },

    setSaved: (rows, save) => {
      if (!isOnline) return;
      rows.forEach((row) => {
        if (row.saved === save) return;
        const targets = save ? [row.latest] : row.mails.filter((m) => m.saved);
        targets.forEach((m) => {
          requestMarkSaved(m, save);
          markSavedInQueryData(m, save);
        });
      });
    },

    toggleSpam: (rows) => {
      if (!isOnline) return;
      const spamTargets = rows
        .flatMap((row) => row.mails)
        .filter((m) => canMarkSpam(m, selectedCategory));
      if (!spamTargets.length) return;

      // In the spam view the action un-marks (Not Spam); everywhere else it
      // marks as spam. Either way the mail leaves the current list.
      const nextIsSpam = selectedCategory !== Category.SpamMails;

      // Where the mail lands: the Spam view when marking, the All Mails view
      // when un-marking. Refreshing it on navigation avoids a stale
      // destination. In the unified view a conversation can span accounts,
      // so each mail's destination is its own account's view.
      const destUrls = new Set(
        spamTargets.map((m) =>
          getMailsQueryUrl(
            resolveMailAccount(m),
            nextIsSpam ? Category.SpamMails : Category.AllMails
          )
        )
      );

      Promise.all(spamTargets.map((m) => requestMarkSpam(m, nextIsSpam)))
        .then((responses) => {
          const failed = responses.find(({ status }) => status !== "success");
          if (failed) throw new Error(failed.message);
          // The mail moved buckets — refresh the destination list so it
          // shows up fresh instead of relying on whatever was cached there.
          destUrls.forEach((destUrl) => queryClient.invalidateQueries(destUrl));
          // The unified folders as well. They are not refetched on mount, so
          // an invalidated one that isn't on screen must refetch now or it
          // would show the mail missing from Spam (or All) when opened.
          queryClient.invalidateQueries({
            predicate: ({ queryKey }) =>
              typeof queryKey === "string" &&
              queryKey.startsWith(UNIFIED_LIST_PREFIX),
            refetchInactive: true
          });
        })
        .catch(() => {
          // The optimistic removal below already took the rows out of the
          // view. If the server rejected the mark, re-fetch so they come
          // back rather than silently vanishing.
          queryClient.invalidateQueries(queryUrl);
        })
        .finally(() => {
          // Spam is a MOVE between account buckets, not a delete. The
          // optimistic update below only decrements the source bucket;
          // rather than hand-maintain the destination's spam count (and
          // create a spam account row when the account had none), reconcile
          // the whole sidebar from the authoritative accounts payload. Also
          // restores the source count if the mark failed. Cheap — accounts
          // is one small response.
          queryClient.invalidateQueries(accountsCache.key);
        });

      // Optimistically evict from the current view, like trash.
      removeFromList(spamTargets);
    }
  };

  // Paired with the error guard above: gating on isSuccess alone would blank
  // the pane the instant a revalidation failed, so render retained data too.
  if (query.isSuccess || query.data) {
    // Retained data must not render as if it were fresh: a failed revalidation
    // leaves a list that can be a week old, and every action on it is
    // fire-and-forget optimistic. The offline banner reports connectivity and
    // can only say "—" for the age on a cold offline start, so this carries the
    // age the banner can't know rather than duplicating it.
    const staleNotice =
      query.data && isShowingStaleData(query) ? (
        <div className="mails_stale_notice" role="status" aria-live="polite">
          Couldn&apos;t refresh — showing mail as of{" "}
          {formatDataAge(query.dataUpdatedAt)}
        </div>
      ) : null;
    const mails = Array.isArray(query.data) ? query.data : [];
    const pagedRows = rows.slice(0, pageSize);
    const isSent = (m: MailHeaderData) => isSentMail(m, domains);

    // Search shows the loaded result count; every folder shows the selected
    // account's count from the accounts buckets (null until they load, in
    // which case the header is the category name alone). The unified view
    // reads `allAccountsCount` instead (`unread_mail_count` for All, summed
    // across own accounts for the other folders); the title above already
    // names the view, so the label names the folder.
    const viewName = selectedCategory;
    const accountCount =
      selectedCategory === Category.Search
        ? null
        : unified
          ? allAccountsCount(accountsQuery.data, selectedCategory)
          : accountCountForCategory(
              accountsQuery.data,
              selectedCategory,
              selectedAccount
            );
    const countLabel =
      selectedCategory === Category.Search
        ? `${mails.length} ${mails.length === 1 ? "result" : "results"}`
        : accountCount
          ? `${viewName} · ${accountCount.count} ${accountCount.noun}`
          : viewName;
    const pagedKeys = pagedRows.map(rowKey);
    const picked = selectedRows(pagedRows, pickedKeys);

    const startSelecting = () => {
      setOpenedKebab("");
      setIsSelecting(true);
    };
    // A plain click flips the row; a shift-click gives every row from the
    // last plain click to this one the state this row is taking.
    const togglePicked = (index: number, extend: boolean) => {
      const key = pagedKeys[index];
      const anchor = lastPicked.current;
      if (extend && anchor !== null && anchor < pagedKeys.length) {
        setPickedKeys((keys) =>
          selectRange(keys, pagedKeys, anchor, index, !keys.has(key))
        );
        return;
      }
      lastPicked.current = index;
      setPickedKeys((keys) => toggleKey(keys, key));
    };

    const listHeader = isSelecting ? (
      <BulkBar
        rows={pagedRows}
        picked={picked}
        category={selectedCategory}
        actions={actions}
        onPickAll={() => setPickedKeys(new Set(pagedKeys))}
        onPickNone={() => {
          setPickedKeys(new Set());
          lastPicked.current = null;
        }}
        onDone={stopSelecting}
      />
    ) : (
      <ListHeader
        countLabel={countLabel}
        onSelect={pagedRows.length ? startSelecting : undefined}
      />
    );

    const result = pagedRows.map((conversation, index) => {
      return (
        <RenderedMail
          key={conversation.latest.id}
          conversation={conversation}
          senders={conversationSenders(conversation, isSent)}
          actions={actions}
          selectedCategory={selectedCategory}
          openedKebab={openedKebab}
          setOpenedKebab={setOpenedKebab}
          density={density}
          isSent={isSent(conversation.latest)}
          isSelecting={isSelecting}
          isSelected={pickedKeys.has(rowKey(conversation))}
          onToggleSelected={(extend) => togglePicked(index, extend)}
        />
      );
    });

    if (!result.length) {
      const { message, others } = emptyFolderState(
        selectedCategory,
        selectedAccount,
        accountsQuery.data,
        unified
      );
      return (
        <div className={containerClass + " empty"}>
          <ListHeader countLabel={countLabel} />
          {staleNotice}
          <p className="empty_state">{message}</p>
          {others.length ? (
            <div className="empty_state_others">
              <p>Other accounts have mail here:</p>
              <ul>
                {others.map((a) => (
                  <li key={a.key}>
                    <button
                      type="button"
                      className="text-button"
                      onClick={() => setSelectedAccount(a.key)}
                    >
                      {a.key} ({a.count})
                    </button>
                  </li>
                ))}
              </ul>
            </div>
          ) : null}
        </div>
      );
    }

    return (
      <div className={containerClass}>
        {listHeader}
        {staleNotice}
        {result}
      </div>
    );
  }

  return <></>;
};

const Mails = ({
  page,
  loadMoreIfShort
}: {
  page: number;
  loadMoreIfShort: () => void;
}) => {
  const { selectedAccount, selectedCategory, preSearchAccount, preSearchCategory } =
    useContext(Context);
  const inSearch = selectedCategory === Category.Search;
  if (!selectedAccount) {
    // In search with no term yet, the list is the pre-search state — the
    // parked account's folder shows under the search box (design doc §9),
    // not the "Welcome to Inbox!" landing page. Outside search, no account
    // still means the landing page.
    if (inSearch && preSearchAccount.current) {
      return (
        <div className="mails_container">
          <SearchBox />
          <RenderedMails
            page={page}
            loadMoreIfShort={loadMoreIfShort}
            account={preSearchAccount.current}
            category={preSearchCategory.current}
          />
        </div>
      );
    }
    return <GettingStarted />;
  }
  if (inSearch) {
    return (
      <div className="mails_container">
        <SearchBox />
        <RenderedMails page={page} loadMoreIfShort={loadMoreIfShort} />
      </div>
    );
  }
  return <RenderedMails page={page} loadMoreIfShort={loadMoreIfShort} />;
};

export default Mails;
