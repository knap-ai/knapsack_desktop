const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..");
const read = (relative) => fs.readFileSync(path.join(root, relative), "utf8");

test("meeting chat reads the active transcript before answering catch-up questions", () => {
  const meeting = read("src/components/organisms/MeetingNotesMode/index.tsx");
  const audio = read("src-tauri/src/audio/audio.rs");
  const server = read("src-tauri/src/server/actix.rs");

  const refresh = meeting.slice(
    meeting.indexOf("const refreshMeetingTranscriptContext = useCallback"),
    meeting.indexOf("const openMeetingChat = async"),
  );
  const catchup = meeting.slice(
    meeting.indexOf('className="notetaker-note__brief-drawer-miss"'),
    meeting.indexOf('className="notetaker-note__brief-drawer-dismiss"'),
  );
  assert.match(refresh, /isRecording\(thread\.id\)[\s\S]*?getLiveTranscript\(thread\.id\)/);
  assert.match(refresh, /if \(thread\.savedTranscript\)[\s\S]*?getSavedTranscript\(thread\.id\.toString\(\)\)/);
  assert.match(catchup, /await refreshMeetingTranscriptContext\(\)[\s\S]*?text: 'What did I miss\?'/);
  assert.doesNotMatch(catchup, /What did I miss\? First state|What did I miss\? Summarize/);
  assert.match(meeting, /summarize only what this meeting’s transcript and notes establish/);
  assert.match(meeting, /Do not substitute the meeting brief, calendar, or other sources for what happened/);
  assert.match(audio, /live_transcript\/\{thread_id\}/);
  assert.match(server, /get_live_transcript/);
});

test("meeting briefs fetch calendar-linked Google files through connected identities", () => {
  const brief = read("src/utils/meetingBriefPreparation.ts");
  const dataSource = read("src/api/data_source.tsx");

  assert.match(brief, /allowConnectedNetwork && !signal\.aborted \? extractGoogleDriveLinks\(meeting\.description/);
  assert.match(
    brief,
    /getGoogleDriveFileText\([\s\S]*?Array\.from\(userEmailSet\)/,
  );
  assert.match(
    brief,
    /addContextDocument\(`Linked Drive file: \$\{linkedFile\.name\}`/,
  );
  assert.match(
    dataSource,
    /for \(const email of Array\.from\(new Set\(accountEmails\.filter\(Boolean\)\)\)\)/,
  );
});

test("meeting briefs use concrete multi-source evidence and honest source badges", () => {
  const meeting = read("src/components/organisms/MeetingNotesMode/index.tsx");
  const brief = read("src/utils/meetingBriefPreparation.ts");
  const studio = read("src-tauri/src/clawd/studio_mcp.rs");
  const service = read("src-tauri/src/clawd/service.rs");
  const actix = read("src-tauri/src/server/actix.rs");

  assert.match(brief, /usefulEmails\.forEach[\s\S]*?addContextDocument/);
  assert.match(brief, /usefulDriveDocuments\.forEach[\s\S]*?addContextDocument/);
  assert.match(brief, /fetch\(`\$\{KN_API_NOTES\}\/list`, \{ signal \}\)/);
  assert.match(brief, /sourceSet\.add\('Previous notes'\)/);
  assert.match(brief, /\/api\/clawd\/service\/meeting-brief\/slack-search/);
  assert.doesNotMatch(brief, /meeting-brief-slack:[\s\S]*?\/api\/clawd\/agent-chat/);
  assert.match(brief, /sourceSet\.add\('Slack'\)/);
  assert.match(
    brief,
    /perSlackResultLimit = Math\.max\(1, Math\.floor\(8000 \/ slackResults\.length\)\)[\s\S]*?slackResults\.forEach[\s\S]*?perSlackResultLimit/,
  );
  assert.match(studio, /READ_ONLY_SLACK_SEARCH_ACTIONS/);
  assert.match(studio, /search_slack_for_meeting_brief/);
  assert.match(service, /meeting_brief_slack_search/);
  assert.match(service, /tokio::time::timeout\([\s\S]*?Duration::from_secs\(8\)/);
  assert.match(actix, /service\(clawd::service::meeting_brief_slack_search\)/);
  assert.match(
    brief,
    /participantMatch \|\| titleScore >= 2/,
  );
  assert.match(brief, /briefEmails[\s\S]*?metadataEmails\.has\(identity\.email\)[\s\S]*?normalizedMetadata\.includes/);
  assert.match(brief, /setTimeout\(abortGather, 15_000\)/);
  assert.match(brief, /fetch\(`\$\{KN_SERVER_HOST\}\/api\/clawd\/service\/meeting-brief\/slack-search`, \{[\s\S]*?\bsignal,/);
  assert.match(brief, /BRIEF_CONTEXT_CHAR_BUDGET = 48000/);
  assert.match(
    brief,
    /remainingContextChars = BRIEF_CONTEXT_CHAR_BUDGET[\s\S]*?content\.slice\(0, remainingContextChars\)/,
  );
  assert.match(
    studio,
    /skipping unavailable Slack workspace[\s\S]*?continue;[\s\S]*?Slack search failed for one query[\s\S]*?continue;/,
  );
  assert.match(studio, /deadline = Instant::now\(\) \+ Duration::from_secs\(7\)/);
  assert.match(
    studio,
    /deadline = Instant::now\(\) \+ Duration::from_secs\(7\);[\s\S]*?connected_connectors\(\)/,
  );
  assert.match(
    studio,
    /checked_duration_since\(Instant::now\(\)\)[\s\S]*?return Ok\(json!\(\{ "results": results \}\)\)/,
  );
  assert.match(
    brief,
    /claimMeetingBrief\(key, authority\)[\s\S]*?if \(!ownsRequest\) return flight\.promise/,
  );
  assert.match(
    brief,
    /Promise\.race\(\[buildBriefContext\(input, identities, otherParticipants, gather\.signal, allowNetwork\)[\s\S]*?fallback\]\)[\s\S]*?flight\.signal\.aborted \|\| authority !== meetingBriefAuthority\(\)[\s\S]*?requestKind: 'brief'[\s\S]*?signal: flight\.signal/,
  );
  assert.match(meeting, /void requestMeetingBrief\(\{ meeting, userEmail, userEmails: userEmailSet/);
  assert.match(brief, /additionalDocuments: \[\.\.\.additionalDocuments,\s*\.\.\.publicPrepEvidence\(publicResearch\)\]/);
  assert.match(brief, /publicResearch\.length \? \[\.\.\.sources, 'Public web'\] : sources/);
  assert.match(brief, /concise but evidence-rich executive meeting brief/);
  assert.doesNotMatch(meeting, /sourceSet\.add\('Web'\)/);
});

test("meeting identity is available from the calendar event before connections load", () => {
  const meeting = read("src/components/organisms/MeetingNotesMode/index.tsx");
  const brief = read("src/utils/meetingBriefPreparation.ts");
  const calendar = read("src/hooks/dataSources/useCalendar.tsx");
  const search = read("src-tauri/src/search.rs");

  assert.match(search, /pub calendar_account_email: String/);
  assert.match(
    search,
    /calendar_account_email: calendar_event\.calendar_account_email/,
  );
  assert.match(calendar, /calendar_account_email: event\.calendar_account_email \|\| ''/);
  assert.match(
    meeting,
    /new Set\(\[userEmail, meeting\?\.calendar_account_email, \.\.\.userEmails\]/,
  );
  assert.match(
    meeting,
    /userEmailSet\.has\(p\.email\.trim\(\)\.toLowerCase\(\)\)/,
  );
  assert.match(meeting, /The user's email identities are:/);
  assert.match(
    brief,
    /contextualUserEmail = meeting\.calendar_account_email\?\.trim\(\) \|\| userEmail/,
  );
  assert.match(brief, /connectionOwnerEmail = userEmail \|\| contextualUserEmail/);
  assert.match(
    brief,
    /getDriveDocumentsIds\(otherParticipantEmails, connectionOwnerEmail\)/,
  );
});

test("chat capability truth aggregates every locally connected Google account", () => {
  const browser = read("src-tauri/src/clawd/browser.rs");
  const functionBody = browser.slice(
    browser.indexOf("fn connected_google_accounts_for_context"),
    browser.indexOf("fn connected_google_accounts_section"),
  );

  assert.match(functionBody, /User::find_all_with_email/);
  assert.match(functionBody, /combined\.entry\(account\)/);
  assert.doesNotMatch(
    functionBody,
    /if !direct\.is_empty\(\) \{\s*return direct/,
  );
});

test("inline code no longer renders as a full-width code block", () => {
  const markdown = read("src/components/molecules/MarkdownDisplay/index.tsx");
  assert.match(markdown, /const isBlock = String\(children\)\.includes/);
  assert.match(markdown, /px-1 py-0\.5/);
});

test("current user's meeting action items open in the contextual meeting chat", () => {
  const meeting = read("src/components/organisms/MeetingNotesMode/index.tsx");
  const markdown = read("src/components/molecules/MarkdownDisplay/index.tsx");

  assert.match(meeting, /isOwnedByCurrentUser\(taskText, userName, userEmail\)/);
  assert.match(meeting, /`knapsack:\/\/prompt\/\$\{encodeURIComponent\(actionItemPrompt\(taskText\)\)\}`/);
  assert.match(meeting, /taskActionHref=\{actionItemHref\}/);
  assert.match(meeting, /onTaskAction=\{openActionItemInMeetingChat\}/);
  assert.match(meeting, /Help me complete this action item from/);
  assert.match(meeting, /Let me review the plan before sending messages/);
  assert.match(markdown, /classNames\.includes\('task-list-item'\)/);
  assert.match(markdown, /child\.properties\?\.type === 'checkbox'/);
  assert.match(markdown, /event\.preventDefault\(\)/);
  assert.match(markdown, /Open this action item in meeting chat/);
});

test("owned action items align wrapped descriptions independently from owner labels", () => {
  const markdown = read("src/components/molecules/MarkdownDisplay/index.tsx");
  const styles = read("src/components/molecules/MarkdownDisplay/markdown-styles.css");

  assert.match(markdown, /splitOwnedActionItem/);
  assert.match(markdown, /sliceRenderedNodesFrom\(taskContent, ownedAction\.descriptionOffset\)/);
  assert.match(markdown, /const findRenderedCheckbox/);
  assert.match(markdown, /children\.map\(findRenderedCheckbox\)\.find\(Boolean\)/);
  assert.match(markdown, /removeRenderedNode\(child, checkbox\)/);
  assert.match(markdown, /if \(remaining === 0\) \{\s*sliced\.push\(node\)/);
  assert.match(markdown, /if \(remaining === 0\) \{\s*slicedChildren\.push\(child\)/);
  assert.match(markdown, /\{renderedDescription\}/);
  assert.doesNotMatch(markdown, /renderActionDescription/);
  assert.match(markdown, /markdown-task-action__owner/);
  assert.match(markdown, /markdown-task-action__description/);
  assert.match(styles, /grid-template-columns: max-content minmax\(0, 1fr\)/);
  assert.match(styles, /\.markdown-task-action__description[\s\S]*overflow-wrap: anywhere/);
  assert.match(styles, /\.markdown-task-action__description > p \{\s*margin: 0;/);
  assert.match(styles, /@media \(max-width: 640px\)[\s\S]*\.markdown-task-action--owned[\s\S]*grid-template-columns: minmax\(0, 1fr\)/);
});

test("meeting notes stream visibly while synthesis is still running", () => {
  const meeting = read("src/components/organisms/MeetingNotesMode/index.tsx");
  const synthesis = read("src/hooks/useMeetingMode.tsx");
  const styles = read("src/main.css");

  assert.match(synthesis, /setStreamingMarkdown\(normalizeMeetingNotesMarkdown\(content\)\)/);
  assert.match(synthesis, /await new Promise<void>/);
  assert.match(meeting, /aria-busy="true" aria-live="polite"/);
  assert.match(meeting, /markdown=\{streamingMarkdown\}/);
  assert.match(meeting, /The first lines will appear here shortly/);
  assert.match(styles, /notetaker-note__processing-track/);
});

test("missing action-item deadlines are omitted instead of rendered as placeholders", () => {
  const prompts = read("src/prompts.ts");
  const normalization = read("src/utils/meetingNotesMarkdown.ts");

  assert.match(prompts, /omit the \*\*Due:\*\* field entirely/);
  assert.doesNotMatch(prompts, /date or "Not specified"/);
  assert.match(normalization, /Not specified/);
});

test("stopping a meeting cannot toggle the feed back into recording", () => {
  const feed = read("src/hooks/feed/useFeed.tsx");
  const sidebar = read("src/components/organisms/NotetakerSidebar/index.tsx");

  assert.match(feed, /isRecording === undefined \? !feedItem\.isRecording : isRecording/);
  assert.match(sidebar, /if \(hasCompletedNotes\) return/);
  assert.match(sidebar, /const meetingHasEnded = recordingHasEnded \|\|/);
});

test("copy notes produces Slack-native emphasis, tasks, links, and tables", () => {
  const meeting = read("src/components/organisms/MeetingNotesMode/index.tsx");
  const formatter = read("src/utils/slackMeetingNotes.ts");
  const copyButton = read("src/components/molecules/CopyButton/index.tsx");

  assert.match(meeting, /copyMeetingNotesForSlack/);
  assert.match(formatter, /ClipboardItem/);
  assert.match(formatter, /'text\/html'/);
  assert.match(formatter, /'text\/plain'/);
  assert.match(formatter, /writeText\(payload\.text\)/);
  assert.match(copyButton, /Copy for Slack/);
});

test("the dedicated Email tab refreshes connected inboxes before claiming a category is empty", () => {
  const app = read("src/App.tsx");
  const emailTab = read("src/components/organisms/EmailTabView/index.tsx");
  const emailView = read("src/components/molecules/EmailAutopilot/index.tsx");

  assert.match(app, /const refreshEmailAutopilot = useCallback/);
  assert.match(app, /key === ConnectionKeys\.GOOGLE_GMAIL \|\| key === ConnectionKeys\.MICROSOFT_OUTLOOK/);
  assert.match(app, /await syncConnections\(userEmail, emailConnections\)/);
  assert.match(app, /await feed\.runEmailAutopilot\(\)/);
  assert.match(emailTab, /refreshStartedRef\.current = true/);
  assert.match(emailTab, /void onRefresh\(\)/);
  assert.match(emailView, /Unable to refresh this category\. Saved messages have been kept\./);
  assert.match(emailView, /void refreshEmails\(\)\.catch/);
  assert.match(emailView, /No matching emails in this category/);
  assert.doesNotMatch(emailView, /You're all caught up!/);
});

test("Brain self-heals an enabled gateway during its startup window", () => {
  const browser = read("src-tauri/src/clawd/browser.rs");
  const brain = read("src/components/organisms/GBrainView/index.tsx");
  const agentRun = browser.slice(
    browser.indexOf('#[post("/api/clawd/agent-run")]'),
    browser.indexOf('#[post("/api/clawd/chat")]'),
  );

  assert.match(agentRun, /gateway_client::ensure_gateway_and_wait\(\)\.await/);
  assert.match(agentRun, /if !gateway_client::is_gateway_port_open\(\)\.await/);
  assert.match(brain, /answer service is still starting/);
  assert.doesNotMatch(brain, /Start Knapsack Chat, then try again/);
});

test("opening the meeting chat suggests a recap without submitting it", () => {
  const meeting = read("src/components/organisms/MeetingNotesMode/index.tsx");
  const open = meeting.match(/const openMeetingChat = async \(\) => \{([\s\S]*?)\n  \}/)?.[1] || "";
  assert.match(open, /await refreshMeetingTranscriptContext\(\)/);
  assert.match(open, /setMeetingChatInitialInput\('What did I miss\?'\)/);
  assert.doesNotMatch(open, /setMeetingChatSubmitRequest/);
  assert.match(meeting, /summarize only what this meeting’s transcript and notes establish/);
});
