use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ammonia::{Builder, UrlRelative};
use base64ct::{Base64, Encoding};
use imap::types::{Fetch, Fetches, Uid};
use imap::{Error, Session};
use imap_proto::types::{BodyContentCommon,BodyStructure,ContentEncoding,SectionPath};
use mailparse::{parse_content_type, parse_header, parse_mail, DispositionType, MailHeaderMap, ParsedMail};

use crate::api::proxys::imap_components::{
	imap_connector,
	Attachment,
	Attributs,
	BoxName,
	ImapMailboxSync,
	ImapMailboxSyncState,
	ImapMail,
	ImapMailContentType,
	ImapMailKey,
	ImapSyncRequest,
	IMAP_AI_CONTENT_MAXIMUM_BYTES,
};
use crate::api::proxys::imap_error::ImapError;
use crate::api::proxys::outbound_policy::{ImapConnection, ValidatedImapDestination};

struct ImapLimits;

impl ImapLimits
{
	const ATTACHMENT_MAXIMUM: usize = 64;
	const ATTACHMENT_FILENAME_MAXIMUM_BYTES: usize = 1_024;
	const ATTACHMENT_MIME_MAXIMUM_BYTES: usize = 255;
	const ATTACHMENT_CONTENT_ID_MAXIMUM_BYTES: usize = 1_024;
	const ATTACHMENT_INDIVIDUAL_MAXIMUM_BYTES: usize = 16 * 1024 * 1024;
	const ATTACHMENT_TOTAL_MAXIMUM_BYTES: usize = 16 * 1024 * 1024;
	const BLACKLIST_ENTRY_MAXIMUM: usize = 128;
	const BOX_NAME_MAXIMUM_BYTES: usize = 1_024;
	const CREDENTIAL_MAXIMUM_BYTES: usize = 4_096;
	const HEADER_MAXIMUM_BYTES: usize = 64 * 1024;
	const MAILBOX_MAXIMUM: usize = 64;
	const MAIL_CONTENT_MAXIMUM_BYTES: usize = 16 * 1024 * 1024;
	const MAIL_AI_PART_MAXIMUM_BYTES: usize = 128 * 1024;
	const MAIL_AI_STRUCTURE_PART_MAXIMUM: usize = 128;
	const MAIL_AI_STRUCTURE_DEPTH_MAXIMUM: usize = 16;
	/// RFC 2046.
	const MAIL_BOUNDARY_MAXIMUM_BYTES: usize = 70;
	/// Searched by all the multiparts of a mail together: 22 times the largest mail. It takes up to
	/// 14 ms per MiB with boundaries and contents only made of dashes.
	const MAIL_BOUNDARY_SEARCH_MAXIMUM_BYTES: usize = 352 * 1024 * 1024;
	const MAIL_CONTENT_TYPE_MAXIMUM: usize = 256;
	/// Lines starting with `--`: signatures, patches, SQL comments and PGP blocks also have some.
	const MAIL_DELIMITER_MAXIMUM: usize = 32 * 1024;
	const MAIL_HEADER_MAXIMUM: usize = 100;
	const MAIL_HEADER_VALUE_MAXIMUM_BYTES: usize = 64 * 1024;
	/// The `Content-*` headers: unlike the others, each part of a mail has its own.
	const MAIL_MIME_HEADER_VALUE_MAXIMUM_BYTES: usize = 8 * 1024;
	const MAIL_RENDERED_CONTENT_MAXIMUM_BYTES: usize = 24 * 1024 * 1024;
	const MAIL_RENDERED_INLINE_MAXIMUM_BYTES: usize = 8 * 1024 * 1024;
	/// Everything received by one operation. The largest legitimate ones are a 16 MiB mail,
	/// and 64 mailbox searches followed by 100 headers of 64 KiB.
	const OPERATION_RESPONSE_MAXIMUM_BYTES: usize = 32 * 1024 * 1024;
	const OPERATION_TIMEOUT: Duration = Duration::from_secs(90);
	/// Twice the levels needed by `MAIL_AI_STRUCTURE_DEPTH_MAXIMUM`, whose parts add a few of their
	/// own (response, parameters, addresses). An unoptimized build already overflows a 2 MiB
	/// stack around 70 nested messages.
	const RESPONSE_DEPTH_MAXIMUM: usize = 48;
	const SYNC_KNOWN_UID_MAXIMUM: usize = Self::MAIL_HEADER_MAXIMUM;
}

/// Progress in `{size}\r\n`, which announces a literal.
#[derive(Clone,Copy)]
enum ImapLiteralMarker
{
	Absent,
	Opened,
	Size(u64),
	Closed(u64),
	Announced(u64),
}

impl ImapLiteralMarker
{
	fn next_get(self, byte: u8) -> Self
	{
		return match (self,byte)
		{
			(_,b'{') => Self::Opened,
			(Self::Opened,b'0'..=b'9') => Self::Size(u64::from(byte - b'0')),
			(Self::Size(size),b'0'..=b'9') => Self::Size(size.saturating_mul(10).saturating_add(u64::from(byte - b'0'))),
			(Self::Size(size),b'}') => Self::Closed(size),
			(Self::Closed(size),b'\r') => Self::Announced(size),
			_ => Self::Absent,
		};
	}
}

#[derive(Clone,Copy)]
enum ImapResponseState
{
	/// The client reads the first line without parsing it.
	Greeting,
	Start,
	/// First word of an untagged response.
	Word,
	/// Tagged, continuation and status responses: they end with free text.
	Text,
	/// The other untagged responses: only made of atoms, lists, quoted strings and literals.
	Data,
	Quoted,
	QuotedEscape,
	Literal(u64),
}

/// `imap-proto` recurses into nested parentheses without any limit, up to a stack overflow that
/// stops the whole server. The nesting is counted here, before the client sees the bytes.
///
/// Quoted strings and literals may hold any parenthesis, so they are skipped, but only where the
/// parser reads them too: otherwise the server could hide a nesting in something that only looks
/// like a literal. What the parser could read differently is refused.
struct ImapResponseScanner
{
	state: ImapResponseState,
	head: Vec<u8>,
	marker: ImapLiteralMarker,
	depth: usize,
}

impl ImapResponseScanner
{
	const STATUS_WORDS: [&'static [u8]; 5] = [b"OK",b"NO",b"BAD",b"BYE",b"PREAUTH"];
	const STATUS_WORD_MAXIMUM_BYTES: usize = 7;
	const UNTAGGED_PREFIX: &'static [u8] = b"* ";

	fn new() -> Self
	{
		return Self {
			state: ImapResponseState::Greeting,
			head: Vec::new(),
			marker: ImapLiteralMarker::Absent,
			depth: 0,
		};
	}

	fn bytes_accept(&mut self, mut bytes: &[u8]) -> bool
	{
		while let Some((byte,following)) = bytes.split_first()
		{
			if let ImapResponseState::Literal(remaining) = self.state
			{
				let skipped = usize::try_from(remaining).unwrap_or(usize::MAX).min(bytes.len());
				self.literal_enter(remaining - skipped as u64);
				bytes = &bytes[skipped..];
				continue;
			}
			let accepted = if (*byte == b'\n') {self.lineEnd_accept()} else {self.byte_accept(*byte)};
			if (!accepted)
			{
				return false;
			}
			bytes = following;
		}
		return true;
	}

	fn byte_accept(&mut self, byte: u8) -> bool
	{
		match self.state
		{
			ImapResponseState::Greeting => return true,
			ImapResponseState::Start =>
			{
				self.head.push(byte);
				if (self.head.len() == Self::UNTAGGED_PREFIX.len())
				{
					self.state = if (self.head == Self::UNTAGGED_PREFIX) {ImapResponseState::Word} else {ImapResponseState::Text};
					self.head.clear();
				}
				return true;
			},
			ImapResponseState::Word =>
			{
				if (byte.is_ascii_alphanumeric())
				{
					if (self.head.len() <= Self::STATUS_WORD_MAXIMUM_BYTES)
					{
						self.head.push(byte);
					}
					return true;
				}
				let isStatus = Self::STATUS_WORDS.iter().any(|word| self.head.eq_ignore_ascii_case(word));
				self.state = if (isStatus) {ImapResponseState::Text} else {ImapResponseState::Data};
			},
			ImapResponseState::Quoted =>
			{
				match byte
				{
					b'"' => self.state = ImapResponseState::Data,
					b'\\' => self.state = ImapResponseState::QuotedEscape,
					_ => {},
				}
				return true;
			},
			ImapResponseState::QuotedEscape =>
			{
				self.state = ImapResponseState::Quoted;
				return true;
			},
			ImapResponseState::Text | ImapResponseState::Data | ImapResponseState::Literal(_) => {},
		}

		self.marker = self.marker.next_get(byte);
		match byte
		{
			b'"' if matches!(self.state,ImapResponseState::Data) => self.state = ImapResponseState::Quoted,
			b'(' => self.depth += 1,
			b')' => self.depth = self.depth.saturating_sub(1),
			_ => {},
		}
		return self.depth <= ImapLimits::RESPONSE_DEPTH_MAXIMUM;
	}

	fn lineEnd_accept(&mut self) -> bool
	{
		let marker = std::mem::replace(&mut self.marker,ImapLiteralMarker::Absent);
		match (self.state,marker)
		{
			// No quoted string spans several lines.
			(ImapResponseState::Quoted | ImapResponseState::QuotedEscape,_) => return false,
			(ImapResponseState::Data,ImapLiteralMarker::Announced(size)) =>
			{
				self.literal_enter(size);
				// The parser reads the size as an u32.
				return u32::try_from(size).is_ok();
			},
			// Either plain text or a literal inside a response code: impossible to tell.
			(ImapResponseState::Text,ImapLiteralMarker::Announced(_)) => return false,
			_ => {},
		}
		self.state = ImapResponseState::Start;
		self.head.clear();
		self.depth = 0;
		return true;
	}

	fn literal_enter(&mut self, remaining: u64)
	{
		self.state = if (remaining == 0) {ImapResponseState::Data} else {ImapResponseState::Literal(remaining)};
	}
}

/// The IMAP client buffers each whole response before handing it over, whatever its size, and
/// parses every line it receives: the connection itself is the only place to bound them.
struct BoundedImapStream<T>
{
	stream: T,
	remainingBytes: usize,
	deadline: Instant,
	scanner: ImapResponseScanner,
	refused: bool,
}

impl<T> BoundedImapStream<T>
{
	fn new(stream: T, deadline: Instant) -> Self
	{
		return Self {
			stream,
			remainingBytes: ImapLimits::OPERATION_RESPONSE_MAXIMUM_BYTES,
			deadline,
			scanner: ImapResponseScanner::new(),
			refused: false,
		};
	}
}

impl<T: Read> Read for BoundedImapStream<T>
{
	fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize>
	{
		if (buffer.is_empty())
		{
			return Ok(0);
		}
		if (self.refused)
		{
			return Err(std::io::Error::other("IMAP response refused"));
		}
		if (self.remainingBytes == 0)
		{
			return Err(std::io::Error::other("IMAP response limit reached"));
		}
		if (Instant::now() >= self.deadline)
		{
			return Err(std::io::Error::new(std::io::ErrorKind::TimedOut,"IMAP operation deadline reached"));
		}
		let length = buffer.len().min(self.remainingBytes);
		let read = self.stream.read(&mut buffer[..length])?;
		self.remainingBytes -= read;
		if (!self.scanner.bytes_accept(&buffer[..read]))
		{
			self.refused = true;
			return Err(std::io::Error::other("IMAP response refused"));
		}
		return Ok(read);
	}
}

impl<T: Write> Write for BoundedImapStream<T>
{
	fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize>
	{
		return self.stream.write(buffer);
	}

	fn flush(&mut self) -> std::io::Result<()>
	{
		return self.stream.flush();
	}
}

struct ImapWorkBudget
{
	deadline: Instant,
	remainingHeaders: usize,
}

struct ImapUidSet
{
	uids: Vec<Uid>,
}

impl ImapUidSet
{
	fn new(mut uids: Vec<Uid>) -> Self
	{
		uids.sort_unstable();
		uids.dedup();
		return Self { uids };
	}

	fn contains(&self, uid: Uid) -> bool
	{
		return self.uids.binary_search(&uid).is_ok();
	}

	fn is_empty(&self) -> bool
	{
		return self.uids.is_empty();
	}

	fn sequence_get(&self) -> String
	{
		let mut parts = Vec::new();
		let Some(first) = self.uids.first().copied()
		else
		{
			return String::new();
		};
		let mut rangeStart = first;
		let mut previous = first;

		for uid in self.uids.iter().copied().skip(1)
		{
			if (uid == previous.saturating_add(1))
			{
				previous = uid;
				continue;
			}
			parts.push(Self::range_format(rangeStart,previous));
			rangeStart = uid;
			previous = uid;
		}
		parts.push(Self::range_format(rangeStart,previous));
		return parts.join(",");
	}

	fn range_format(start: Uid, end: Uid) -> String
	{
		if (start == end)
		{
			return start.to_string();
		}
		return format!("{}:{}",start,end);
	}
}

struct ImapMailboxDelta
{
	newUids: HashSet<Uid>,
	removedUids: Vec<Uid>,
}

impl ImapMailboxDelta
{
	fn new(state: Option<&ImapMailboxSyncState>, uidValidity: u32, unseenUids: HashSet<Uid>) -> Self
	{
		let knownUids = state
			.filter(|state| state.uidValidity == Some(uidValidity))
			.map(|state| state.knownUids.iter().copied().collect::<HashSet<_>>())
			.unwrap_or_default();
		let newUids = unseenUids.difference(&knownUids).copied().collect::<HashSet<_>>();
		let mut removedUids = knownUids.difference(&unseenUids).copied().collect::<Vec<_>>();
		removedUids.sort_unstable();
		return Self { newUids, removedUids };
	}
}

impl ImapWorkBudget
{
	fn new() -> Self
	{
		return Self {
			deadline: Instant::now() + ImapLimits::OPERATION_TIMEOUT,
			remainingHeaders: ImapLimits::MAIL_HEADER_MAXIMUM,
		};
	}

	fn active_require(&self) -> Result<(), ImapError>
	{
		if (Instant::now() >= self.deadline)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		return Ok(());
	}

	fn trackedUids_get(&mut self, results: HashSet<Uid>) -> Result<HashSet<Uid>, ImapError>
	{
		self.active_require()?;
		if (results.contains(&0))
		{
			return Err(ImapError::SERVER_ERROR);
		}
		let mut uids = results.into_iter().collect::<Vec<_>>();
		uids.sort_unstable_by(|left, right| right.cmp(left));
		uids.truncate(self.remainingHeaders);
		self.remainingHeaders = self.remainingHeaders.saturating_sub(uids.len());
		return Ok(uids.into_iter().collect());
	}

}

pub(super) struct ImapProxy
{
	config: imap_connector,
	destination: ValidatedImapDestination,
}

impl ImapProxy
{
	pub(super) fn new(config: imap_connector, destination: ValidatedImapDestination) -> Result<Self, ImapError>
	{
		let proxy = Self { config, destination };
		proxy.config_validate()?;
		return Ok(proxy);
	}

	pub(super) fn listbox_get(self) -> Result<Vec<BoxName>, ImapError>
	{
		let (mut session, isGmail) = self.connection_get("list")?;
		let result = self.mailboxes_get(&mut session,isGmail,"list");
		Self::session_close(session,result.is_ok());
		return result;
	}

	pub(super) fn sync_get(self, request: ImapSyncRequest) -> Result<Vec<ImapMailboxSync>, ImapError>
	{
		self.syncRequest_validate(&request)
			.map_err(|error| error.trace("sync","request_validation",None))?;
		let configuredMailboxes = self.config.selectedBoxNames_get().map(|boxNames| {
			return boxNames.iter().map(|boxName| ImapMailboxSyncState {
				boxName: boxName.clone(),
				uidValidity: None,
				knownUids: Vec::new(),
			}).collect::<Vec<_>>();
		});
		if (self.config.extra.is_none()
			|| request.mailboxes.as_ref().is_some_and(Vec::is_empty)
			|| configuredMailboxes.as_ref().is_some_and(Vec::is_empty))
		{
			return Ok(Vec::new());
		}

		let mut budget = ImapWorkBudget::new();
		let (mut session, isGmail) = self.connection_get("sync")?;
		let mut mailboxStates = match request.mailboxes
		{
			Some(mailboxes) => mailboxes,
			None => match configuredMailboxes
			{
				Some(mailboxes) => mailboxes,
				None => self.mailboxes_get(&mut session,isGmail,"sync")?
					.into_iter()
					.filter(|mailbox| !mailbox.attributes.is_uninteresting())
					.map(|mailbox| ImapMailboxSyncState {
						boxName: mailbox.name,
						uidValidity: None,
						knownUids: Vec::new(),
					})
					.collect(),
			},
		};
		mailboxStates.sort_unstable_by(|left,right| left.boxName.cmp(&right.boxName));
		mailboxStates.dedup_by(|left,right| left.boxName == right.boxName);

		let syncResult = mailboxStates.into_iter().enumerate().try_fold(Vec::new(), |mut result,(mailboxIndex,mailboxState)| {
			budget.active_require()
				.map_err(|error| error.trace("sync","budget",Some(mailboxIndex)))?;
			if (Self::mailbox_isAutomaticallyExcluded(&mailboxState.boxName,isGmail)
				|| !self.config.isBoxSelected(&mailboxState.boxName))
			{
				return Ok(result);
			}
			if let Some(mailbox) = Self::mailboxSync_get(&mut session,&mailboxState,&mut budget,mailboxIndex)?
			{
				result.push(mailbox);
			}
			return Ok::<Vec<ImapMailboxSync>,ImapError>(result);
		});
		Self::session_close(session,syncResult.is_ok());
		return syncResult;
	}

	fn mailboxSync_get<T: Read + Write>(
		session: &mut Session<T>,
		state: &ImapMailboxSyncState,
		budget: &mut ImapWorkBudget,
		mailboxIndex: usize,
	) -> Result<Option<ImapMailboxSync>, ImapError>
	{
		let mailbox = match session.select(&state.boxName)
		{
			Ok(mailbox) => mailbox,
			Err(error @ (Error::No(_) | Error::Bad(_))) =>
			{
				use Htrace::components::level::Level;
				use Htrace::HTrace;

				HTrace!(
					(Level::WARNING)
					"[IMAP proxy] operation=sync stage=mailbox_select mailbox_index={} source={} action=skip",
					mailboxIndex,
					ImapError::imapSource_get(&error)
				);
				return Ok(None);
			},
			Err(error) =>
			{
				return Err(ImapError::fromImapAt(error,"sync","mailbox_select",Some(mailboxIndex)));
			},
		};
		let uidValidity = mailbox.uid_validity.filter(|uidValidity| *uidValidity > 0)
			.ok_or_else(|| ImapError::SERVER_ERROR.trace("sync","uid_validity",Some(mailboxIndex)))?;
		let unseenUids = session.uid_search(
			"UNSEEN UNKEYWORD $Junk UNKEYWORD $Spam UNDELETED UNANSWERED UNDRAFT",
		).map_err(|error| ImapError::fromImapAt(error,"sync","mailbox_search",Some(mailboxIndex)))?;
		let trackedUids = budget.trackedUids_get(unseenUids)
			.map_err(|error| error.trace("sync","search_result",Some(mailboxIndex)))?;
		let delta = ImapMailboxDelta::new(Some(state),uidValidity,trackedUids);
		let mails = ImapMailParser::headers_get(session,delta.newUids,budget,mailboxIndex)?;
		return Ok(Some(ImapMailboxSync {
			boxName: state.boxName.clone(),
			uidValidity,
			removedUids: delta.removedUids,
			mails,
		}));
	}

	pub(super) fn mailContent_get(self, mail: ImapMailKey) -> Result<ImapMail, ImapError>
	{
		Self::mailKey_validate(&mail)
			.map_err(|error| error.trace("content","mail_key",None))?;
		let budget = ImapWorkBudget::new();
		let (mut session, _) = self.connection_get("content")?;
		let result = Self::mailContentFromSession_get(&mut session,&mail,&budget);
		Self::session_close(session,result.is_ok());
		return result;
	}

	pub(super) fn mailAiContent_get(self, mail: ImapMailKey) -> Result<String, ImapError>
	{
		Self::mailKey_validate(&mail)
			.map_err(|error| error.trace("ai_content","mail_key",None))?;
		let budget = ImapWorkBudget::new();
		let (mut session, _) = self.connection_get("ai_content")?;
		let result = Self::mailAiContentFromSession_get(&mut session,&mail,&budget);
		Self::session_close(session,result.is_ok());
		return result;
	}

	fn mailAiContentFromSession_get<T: Read + Write>(
		session: &mut Session<T>,
		mail: &ImapMailKey,
		budget: &ImapWorkBudget,
	) -> Result<String,ImapError>
	{
		budget.active_require()
			.map_err(|error| error.trace("ai_content","budget",None))?;
		let mailbox = session.select(&mail.boxName)
			.map_err(|error| ImapError::fromImapAt(error,"ai_content","mailbox_select",None))?;
		Self::mailKeyValidity_require(mail,mailbox.uid_validity)
			.map_err(|error| error.trace("ai_content","uid_validity",None))?;
		let structures = session.uid_fetch(mail.uid.to_string(),"(BODYSTRUCTURE)")
			.map_err(|error| ImapError::fromImapAt(error,"ai_content","structure_fetch",None))?;
		let structure = structures.iter()
			.find(|message| message.uid == Some(mail.uid))
			.and_then(Fetch::bodystructure)
			.ok_or_else(|| ImapError::MAIL_NOT_FOUND.trace("ai_content","structure_missing",None))?;
		let part = ImapMailParser::aiPart_get(structure)
			.map_err(|error| error.trace("ai_content","structure_parse",None))?;
		budget.active_require()
			.map_err(|error| error.trace("ai_content","body_budget",None))?;
		let query = part.query_get();
		let contents = session.uid_fetch(mail.uid.to_string(),query)
			.map_err(|error| ImapError::fromImapAt(error,"ai_content","body_fetch",None))?;
		let message = contents.iter().find(|message| message.uid == Some(mail.uid))
			.ok_or_else(|| ImapError::MAIL_NOT_FOUND.trace("ai_content","body_missing",None))?;
		let body = part.body_get(message)
			.ok_or_else(|| ImapError::MAIL_NOT_FOUND.trace("ai_content","part_missing",None))?;
		if (body.len() > ImapLimits::MAIL_AI_PART_MAXIMUM_BYTES)
		{
			return Err(ImapError::RESOURCE_LIMIT.trace("ai_content","body_size",None));
		}
		return part.decode(body)
			.map_err(|error| error.trace("ai_content","body_decode",None));
	}

	fn mailContentFromSession_get<T: Read + Write>(
		session: &mut Session<T>,
		mail: &ImapMailKey,
		budget: &ImapWorkBudget,
	) -> Result<ImapMail, ImapError>
	{
		budget.active_require()
			.map_err(|error| error.trace("content","budget",None))?;
		let mailbox = session.select(&mail.boxName)
			.map_err(|error| ImapError::fromImapAt(error,"content","mailbox_select",None))?;
		Self::mailKeyValidity_require(mail,mailbox.uid_validity)
			.map_err(|error| error.trace("content","uid_validity",None))?;
		let query = format!(
			"(RFC822.SIZE BODY.PEEK[]<0.{}>)",
			ImapLimits::MAIL_CONTENT_MAXIMUM_BYTES + 1,
		);
		let results = session.uid_fetch(mail.uid.to_string(), query)
			.map_err(|error| {
				let _ = ImapError::fromImapAt(error,"content","mail_fetch",None);
				return ImapError::MAIL_NOT_FOUND;
			})?;
		let mail = ImapMailParser::fromFetch(
			mail.uid,
			results,
			Some(ImapLimits::MAIL_CONTENT_MAXIMUM_BYTES),
		).map_err(|error| error.trace("content","mail_parse",None))?
			.ok_or_else(|| ImapError::MAIL_NOT_FOUND.trace("content","mail_missing",None))?;
		return Ok(mail);
	}

	pub(super) fn mailSeen_set(self, mail: ImapMailKey) -> Result<(), ImapError>
	{
		Self::mailKey_validate(&mail)
			.map_err(|error| error.trace("seen","mail_key",None))?;
		let budget = ImapWorkBudget::new();
		let (mut session, _) = self.connection_get("seen")?;
		let result = Self::mailSeenInSession_set(&mut session,&mail,&budget);
		Self::session_close(session,result.is_ok());
		return result;
	}

	fn mailSeenInSession_set<T: Read + Write>(
		session: &mut Session<T>,
		mail: &ImapMailKey,
		budget: &ImapWorkBudget,
	) -> Result<(), ImapError>
	{
		budget.active_require()
			.map_err(|error| error.trace("seen","budget",None))?;
		let mailbox = session.select(&mail.boxName)
			.map_err(|error| ImapError::fromImapAt(error,"seen","mailbox_select",None))?;
		Self::mailKeyValidity_require(mail,mailbox.uid_validity)
			.map_err(|error| error.trace("seen","uid_validity",None))?;
		session.uid_store(mail.uid.to_string(), "+FLAGS.SILENT (\\Seen)")
			.map_err(|error| ImapError::fromImapAt(error,"seen","mail_store",None))?;
		return Ok(());
	}

	fn config_validate(&self) -> Result<(), ImapError>
	{
		if (self.config.username.len() > ImapLimits::CREDENTIAL_MAXIMUM_BYTES
			|| self.config.password.len() > ImapLimits::CREDENTIAL_MAXIMUM_BYTES)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		if let Some(extra) = &self.config.extra
		{
			if (extra.boxBlackList.len() > ImapLimits::BLACKLIST_ENTRY_MAXIMUM
				|| extra.flagBlackList.len() > ImapLimits::BLACKLIST_ENTRY_MAXIMUM
				|| extra.boxAllowList.as_ref().is_some_and(|boxAllowList| {
					return boxAllowList.len() > ImapLimits::MAILBOX_MAXIMUM
						|| boxAllowList.iter().any(|entry| {
							return entry.is_empty() || entry.len() > ImapLimits::BOX_NAME_MAXIMUM_BYTES;
						});
				})
				|| extra.boxBlackList.iter().chain(extra.flagBlackList.iter())
					.any(|entry| entry.len() > ImapLimits::BOX_NAME_MAXIMUM_BYTES))
			{
				return Err(ImapError::RESOURCE_LIMIT);
			}
		}
		return Ok(());
	}

	fn syncRequest_validate(&self, request: &ImapSyncRequest) -> Result<(), ImapError>
	{
		let Some(mailboxes) = &request.mailboxes
		else
		{
			return Ok(());
		};
		if (mailboxes.len() > ImapLimits::MAILBOX_MAXIMUM)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		let mut boxNames = HashSet::new();
		let mut knownUidCount = 0usize;
		for mailbox in mailboxes
		{
			Self::boxName_validate(&mailbox.boxName)?;
			if (!boxNames.insert(mailbox.boxName.as_str())
				|| (mailbox.uidValidity.is_none() && !mailbox.knownUids.is_empty())
				|| mailbox.knownUids.contains(&0))
			{
				return Err(ImapError::RESOURCE_LIMIT);
			}
			knownUidCount = knownUidCount.saturating_add(mailbox.knownUids.len());
		}
		if (knownUidCount > ImapLimits::SYNC_KNOWN_UID_MAXIMUM)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		return Ok(());
	}

	fn connection_get(&self, operation: &'static str) -> Result<(Session<BoundedImapStream<ImapConnection>>, bool), ImapError>
	{
		let isGmail = self.config.isGmail();
		let deadline = Instant::now() + ImapLimits::OPERATION_TIMEOUT;
		let connection = self.destination.connection_get(deadline)
			.map_err(|error| ImapError::fromImapAt(error,operation,"connection",None))?;
		let mut client = imap::Client::new(BoundedImapStream::new(connection,deadline));
		client.read_greeting()
			.map_err(|error| ImapError::fromImapAt(error,operation,"greeting",None))?;
		let session = client
			.login(self.config.username.clone(), self.config.password.clone())
			.map_err(|error| ImapError::fromImapAt(error.0,operation,"login",None))?;
		return Ok((session, isGmail));
	}

	/// After a response it could not parse, the client would read the next line as a new response,
	/// while `ImapResponseScanner` may still be inside a literal: such a session is only dropped.
	fn session_close<T: Read + Write>(mut session: Session<T>, isSynchronized: bool)
	{
		if (isSynchronized)
		{
			let _ = session.logout();
		}
	}

	fn mailboxes_get(
		&self,
		session: &mut Session<BoundedImapStream<ImapConnection>>,
		isGmail: bool,
		operation: &'static str,
	) -> Result<Vec<BoxName>, ImapError>
	{
		let names = session.list(None, Some("*"))
			.map_err(|error| ImapError::fromImapAt(error,operation,"mailbox_list",None))?;
		let mut mailboxes = Vec::new();
		for result in names.iter()
		{
			if (Self::mailbox_isAutomaticallyExcluded(result.name(),isGmail))
			{
				continue;
			}
			Self::boxName_validate(result.name())
				.map_err(|error| error.trace(operation,"mailbox_name",None))?;
			let mut attributes = Attributs::default();
			result.attributes().iter().for_each(|attribute| attributes.add(attribute));
			mailboxes.push(BoxName { name: result.name().to_string(), attributes });
			if (mailboxes.len() >= ImapLimits::MAILBOX_MAXIMUM)
			{
				break;
			}
		}
		return Ok(mailboxes);
	}

	fn mailbox_isAutomaticallyExcluded(boxName: &str, isGmail: bool) -> bool
	{
		return isGmail && boxName.eq_ignore_ascii_case("INBOX");
	}

	fn boxName_validate(boxName: &str) -> Result<(), ImapError>
	{
		if (boxName.is_empty() || boxName.len() > ImapLimits::BOX_NAME_MAXIMUM_BYTES)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		return Ok(());
	}

	fn mailKey_validate(mail: &ImapMailKey) -> Result<(), ImapError>
	{
		Self::boxName_validate(&mail.boxName)?;
		if (mail.uid == 0 || mail.uidValidity == 0)
		{
			return Err(ImapError::MAIL_NOT_FOUND);
		}
		return Ok(());
	}

	fn mailKeyValidity_require(mail: &ImapMailKey, uidValidity: Option<u32>) -> Result<(), ImapError>
	{
		if (uidValidity != Some(mail.uidValidity))
		{
			return Err(ImapError::MAIL_NOT_FOUND);
		}
		return Ok(());
	}
}

#[derive(Clone,Debug,Eq,PartialEq)]
enum ImapAiPartSection
{
	FullText,
	Part(Vec<u32>),
}

#[derive(Clone,Copy,Debug,Eq,PartialEq,Ord,PartialOrd)]
enum ImapAiPartKind
{
	Plain,
	Html,
}

#[derive(Clone,Debug,Eq,PartialEq)]
struct ImapAiPart
{
	section: ImapAiPartSection,
	kind: ImapAiPartKind,
	charset: String,
	transferEncoding: &'static str,
}

impl ImapAiPart
{
	fn query_get(&self) -> String
	{
		let section = match &self.section
		{
			ImapAiPartSection::FullText => "TEXT".to_string(),
			ImapAiPartSection::Part(path) => path.iter().map(u32::to_string).collect::<Vec<_>>().join("."),
		};
		return format!(
			"(BODY.PEEK[{}]<0.{}>)",
			section,
			ImapLimits::MAIL_AI_PART_MAXIMUM_BYTES + 1,
		);
	}

	fn body_get<'a>(&self,message: &'a Fetch<'_>) -> Option<&'a [u8]>
	{
		return match &self.section
		{
			ImapAiPartSection::FullText => message.text(),
			ImapAiPartSection::Part(path) => message.section(&SectionPath::Part(path.clone(),None)),
		};
	}

	fn decode(&self,body: &[u8]) -> Result<String,ImapError>
	{
		let headers = format!(
			"Content-Type: text/{}; charset=\"{}\"\r\nContent-Transfer-Encoding: {}\r\n\r\n",
			match self.kind {ImapAiPartKind::Plain => "plain",ImapAiPartKind::Html => "html"},
			self.charset,
			self.transferEncoding,
		);
		let mut raw = Vec::with_capacity(headers.len().saturating_add(body.len()));
		raw.extend_from_slice(headers.as_bytes());
		raw.extend_from_slice(body);
		let parsed = parse_mail(&raw).map_err(|_| ImapError::MAIL_NOT_FOUND)?;
		let content = parsed.get_body().map_err(|_| ImapError::MAIL_NOT_FOUND)?;
		let mut content = match self.kind
		{
			ImapAiPartKind::Plain => content.trim().to_string(),
			ImapAiPartKind::Html => ImapMailParser::htmlText_get(
				&ImapMailParser::html_sanitize(&content,&[])?
			),
		};
		if (content.len() > IMAP_AI_CONTENT_MAXIMUM_BYTES)
		{
			const TRUNCATED_MARKER: &str = "\n[WebHome: email content truncated at 64 KiB]";
			let mut end = IMAP_AI_CONTENT_MAXIMUM_BYTES.saturating_sub(TRUNCATED_MARKER.len());
			while (!content.is_char_boundary(end)) {end -= 1;}
			content.truncate(end);
			content.push_str(TRUNCATED_MARKER);
		}
		return Ok(content);
	}
}

struct ImapMailParser;

impl ImapMailParser
{
	fn aiPart_get(structure: &BodyStructure<'_>) -> Result<ImapAiPart,ImapError>
	{
		let mut candidates = Vec::new();
		let mut path = Vec::new();
		let mut visited = 0;
		let mut oversized = false;
		Self::aiParts_collect(structure,&mut path,&mut candidates,&mut visited,&mut oversized)?;
		candidates.sort_by(|left,right| left.kind.cmp(&right.kind));
		return candidates.into_iter().next().ok_or_else(|| {
			if (oversized) {ImapError::RESOURCE_LIMIT} else {ImapError::MAIL_NOT_FOUND}
		});
	}

	fn aiParts_collect(
		structure: &BodyStructure<'_>,
		path: &mut Vec<u32>,
		candidates: &mut Vec<ImapAiPart>,
		visited: &mut usize,
		oversized: &mut bool,
	) -> Result<(),ImapError>
	{
		*visited = visited.saturating_add(1);
		if (*visited > ImapLimits::MAIL_AI_STRUCTURE_PART_MAXIMUM
			|| path.len() > ImapLimits::MAIL_AI_STRUCTURE_DEPTH_MAXIMUM)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		match structure
		{
			BodyStructure::Text {common,other,..} => {
				if (Self::aiPart_isAttachment(common)) {return Ok(());}
				let kind = if (common.ty.subtype.eq_ignore_ascii_case("plain"))
				{
					ImapAiPartKind::Plain
				}
				else if (common.ty.subtype.eq_ignore_ascii_case("html"))
				{
					ImapAiPartKind::Html
				}
				else
				{
					return Ok(());
				};
				if (other.octets as usize > ImapLimits::MAIL_AI_PART_MAXIMUM_BYTES)
				{
					*oversized = true;
					return Ok(());
				}
				let transferEncoding = match &other.transfer_encoding
				{
					ContentEncoding::SevenBit => "7bit",
					ContentEncoding::EightBit => "8bit",
					ContentEncoding::Binary => "binary",
					ContentEncoding::Base64 => "base64",
					ContentEncoding::QuotedPrintable => "quoted-printable",
					ContentEncoding::Other(_) => return Ok(()),
				};
				let charset = common.ty.params.as_ref().and_then(|parameters| {
					return parameters.iter().find(|(name,_)| name.eq_ignore_ascii_case("charset"))
						.map(|(_,value)| value.as_ref());
				}).unwrap_or("us-ascii");
				if (!Self::aiCharset_isValid(charset)) {return Ok(());}
				let section = if (path.is_empty())
				{
					ImapAiPartSection::FullText
				}
				else
				{
					ImapAiPartSection::Part(path.clone())
				};
				candidates.push(ImapAiPart {
					section,kind,charset: charset.to_string(),transferEncoding,
				});
			},
			BodyStructure::Multipart {bodies,..} => {
				for (index,body) in bodies.iter().enumerate()
				{
					let part = u32::try_from(index).ok().and_then(|index| index.checked_add(1))
						.ok_or(ImapError::RESOURCE_LIMIT)?;
					path.push(part);
					let result = Self::aiParts_collect(body,path,candidates,visited,oversized);
					path.pop();
					result?;
				}
			},
			BodyStructure::Basic {..} | BodyStructure::Message {..} => {},
		}
		return Ok(());
	}

	fn aiPart_isAttachment(common: &BodyContentCommon<'_>) -> bool
	{
		if (common.disposition.as_ref().is_some_and(|disposition| {
			return disposition.ty.eq_ignore_ascii_case("attachment")
				|| disposition.params.as_ref().is_some_and(|parameters| parameters.iter()
					.any(|(name,_)| name.eq_ignore_ascii_case("filename")));
		}))
		{
			return true;
		}
		return common.ty.params.as_ref().is_some_and(|parameters| parameters.iter()
			.any(|(name,_)| name.eq_ignore_ascii_case("name")));
	}

	fn aiCharset_isValid(charset: &str) -> bool
	{
		return !charset.is_empty() && charset.len() <= 64
			&& charset.bytes().all(|value| value.is_ascii_alphanumeric() || matches!(value,b'-' | b'_' | b'.'));
	}

	fn headers_get<T: Read + Write>(
		session: &mut Session<T>,
		results: HashSet<Uid>,
		budget: &mut ImapWorkBudget,
		mailboxIndex: usize,
	) -> Result<Vec<ImapMail>, ImapError>
	{
		let selectedUids = ImapUidSet::new(results.into_iter().collect());
		if (selectedUids.is_empty())
		{
			return Ok(Vec::new());
		}
		budget.active_require()
			.map_err(|error| error.trace("sync","header_budget",Some(mailboxIndex)))?;
		let query = format!(
			"(INTERNALDATE BODY.PEEK[HEADER.FIELDS (SUBJECT FROM TO)]<0.{}>)",
			ImapLimits::HEADER_MAXIMUM_BYTES + 1,
		);
		let fetches = session.uid_fetch(selectedUids.sequence_get(),query)
			.map_err(|error| ImapError::fromImapAt(error,"sync","header_fetch",Some(mailboxIndex)))?;
		let mut mails = Vec::new();
		for message in fetches.iter()
		{
			budget.active_require()
				.map_err(|error| error.trace("sync","header_parse_budget",Some(mailboxIndex)))?;
			let Some(uid) = message.uid.filter(|uid| selectedUids.contains(*uid))
			else
			{
				continue;
			};
			match Self::fromMessage(uid,message,None)
			{
				Ok(mail) => mails.push(mail),
				Err(ImapError::RESOURCE_LIMIT) => {},
				Err(error) => return Err(error.trace("sync","header_parse",Some(mailboxIndex))),
			}
		}
		return Ok(mails);
	}

	fn fromFetch(
		uid: u32,
		messages: Fetches,
		bodyMaximumBytes: Option<usize>,
	) -> Result<Option<ImapMail>, ImapError>
	{
		let message = messages.iter()
			.find(|message| message.uid == Some(uid));
		let Some(message) = message
		else
		{
			return Ok(None);
		};
		return Self::fromMessage(uid,message,bodyMaximumBytes).map(Some);
	}

	fn fromMessage(
		uid: u32,
		message: &Fetch,
		bodyMaximumBytes: Option<usize>,
	) -> Result<ImapMail, ImapError>
	{
		let mut mailData = ImapMail {
			uid,
			subject: None,
			..Default::default()
		};
		if let Some(header) = message.header()
		{
			if let Ok(parsed) = Self::mail_parse(Self::completeHeaders_get(header))
			{
				mailData.subject = parsed.headers.get_first_value("Subject");
				mailData.from = parsed.headers.get_first_value("From").unwrap_or_default();
				mailData.to = parsed.headers.get_first_value("To").unwrap_or_default();
			}
		}
		if let Some(maximumBytes) = bodyMaximumBytes
		{
			if (message.size.is_some_and(|size| size as usize > maximumBytes))
			{
				return Err(ImapError::RESOURCE_LIMIT);
			}
			if let Some(body) = message.body()
			{
				if (body.len() > maximumBytes)
				{
					return Err(ImapError::RESOURCE_LIMIT);
				}
				if (!body.is_empty())
				{
					let parsed = Self::mail_parse(body)?;
					mailData.subject = parsed.headers.get_first_value("Subject").or(mailData.subject);
					mailData.from = parsed.headers.get_first_value("From").unwrap_or(mailData.from);
					mailData.to = parsed.headers.get_first_value("To").unwrap_or(mailData.to);
					Self::bodyContent_apply(&mut mailData, &parsed)?;
					Self::content_finalize(&mut mailData)?;
				}
			}
		}
		if let Some(date) = message.internal_date()
		{
			mailData.date = date.timestamp();
		}
		return Ok(mailData);
	}

	/// `parse_mail` recurses into nested multiparts without any limit, up to a stack overflow that
	/// stops the whole server. Each level needs its own `Content-Type` header, always at the start
	/// of a line, so their number bounds the depth. In the same way each part starts after its own
	/// line beginning with `--`.
	///
	/// Each multipart searches its boundary at most once in everything after its own header, so
	/// nested ones search the same content again: the total is bounded, whatever their number.
	fn mail_parse(raw: &[u8]) -> Result<ParsedMail<'_>, ImapError>
	{
		const HEADER_NAME: &[u8] = b"content-type:";

		let mut contentTypes = 0usize;
		let mut delimiters = 0usize;
		let mut searchedBytes = 0usize;
		let mut lineStart = 0usize;
		for line in raw.split(|byte| *byte == b'\n')
		{
			if (line.starts_with(b"--"))
			{
				delimiters += 1;
			}
			else if (line.get(..HEADER_NAME.len()).is_some_and(|name| name.eq_ignore_ascii_case(HEADER_NAME)))
			{
				contentTypes += 1;
				if (Self::contentType_isSearched(&raw[lineStart..])?)
				{
					searchedBytes = searchedBytes.saturating_add(raw.len() - lineStart);
				}
			}
			if (contentTypes > ImapLimits::MAIL_CONTENT_TYPE_MAXIMUM
				|| delimiters > ImapLimits::MAIL_DELIMITER_MAXIMUM
				|| searchedBytes > ImapLimits::MAIL_BOUNDARY_SEARCH_MAXIMUM_BYTES)
			{
				return Err(ImapError::RESOURCE_LIMIT);
			}
			lineStart += line.len() + 1;
		}
		let mut parsed = parse_mail(raw).map_err(|_| ImapError::MAIL_NOT_FOUND)?;
		Self::oversizedHeaders_remove(&mut parsed);
		return Ok(parsed);
	}

	/// `mailparse` decodes a header only when it is asked for, in a time growing with the square of
	/// its size: once removed here, an oversized one is simply absent for all its functions.
	fn oversizedHeaders_remove(root: &mut ParsedMail<'_>)
	{
		const MIME_PREFIX: &[u8] = b"content-";

		let mut pending = vec![root];
		while let Some(part) = pending.pop()
		{
			part.headers.retain(|header| {
				let isMime = header.get_key_raw().get(..MIME_PREFIX.len())
					.is_some_and(|prefix| prefix.eq_ignore_ascii_case(MIME_PREFIX));
				let maximumBytes = if (isMime) {ImapLimits::MAIL_MIME_HEADER_VALUE_MAXIMUM_BYTES}
					else {ImapLimits::MAIL_HEADER_VALUE_MAXIMUM_BYTES};
				return header.get_value_raw().len() <= maximumBytes;
			});
			pending.extend(part.subparts.iter_mut());
		}
	}

	/// The headers are fetched up to a limit: the one cut by this limit is left out.
	fn completeHeaders_get(raw: &[u8]) -> &[u8]
	{
		let Some(fetched) = raw.get(..=ImapLimits::HEADER_MAXIMUM_BYTES)
		else
		{
			return raw;
		};
		let end = fetched.windows(2)
			.rposition(|bytes| bytes[0] == b'\n' && !matches!(bytes[1],b' ' | b'\t'))
			.map_or(0,|lineEnd| lineEnd + 1);
		return &fetched[..end];
	}

	/// Whether `parse_mail` would search a boundary after this header. Read with `mailparse` itself:
	/// folded lines, encoded words and split parameters (`boundary*0=`) then give the same result.
	fn contentType_isSearched(raw: &[u8]) -> Result<bool, ImapError>
	{
		let (header,_) = parse_header(raw).map_err(|_| ImapError::MAIL_NOT_FOUND)?;
		if (header.get_value_raw().len() > ImapLimits::MAIL_MIME_HEADER_VALUE_MAXIMUM_BYTES)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		let contentType = parse_content_type(&header.get_value());
		if (!contentType.mimetype.starts_with("multipart/"))
		{
			return Ok(false);
		}
		let Some(boundary) = contentType.params.get("boundary")
		else
		{
			return Ok(false);
		};
		if (boundary.len() > ImapLimits::MAIL_BOUNDARY_MAXIMUM_BYTES)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		return Ok(true);
	}

	fn bodyContent_apply(mailData: &mut ImapMail, root: &ParsedMail) -> Result<(), ImapError>
	{
		let mut pending = vec![root];
		while let Some(body) = pending.pop()
		{
			match body.ctype.mimetype.as_str()
			{
				"text/plain" =>
				{
					if mailData.content.is_none() && let Ok(text) = body.get_body()
					{
						mailData.content = ImapMailContentType::Text(text);
					}
				},
				"text/html" =>
				{
					if mailData.content.is_not_html() && let Ok(text) = body.get_body()
					{
						mailData.content = ImapMailContentType::Html(text);
					}
				},
				"multipart/alternative" | "multipart/mixed" | "multipart/related" =>
				{
					pending.extend(body.subparts.iter());
				},
				_ => Self::attachment_apply(mailData, body)?,
			}
		}
		return Ok(());
	}

	fn content_finalize(mailData: &mut ImapMail) -> Result<(), ImapError>
	{
		let content = std::mem::take(&mut mailData.content);
		mailData.content = match content
		{
			ImapMailContentType::Html(html) => ImapMailContentType::Html(Self::html_sanitize(&html,&mailData.parts)?),
			ImapMailContentType::Text(text) =>
			{
				if (text.len() > ImapLimits::MAIL_RENDERED_CONTENT_MAXIMUM_BYTES)
				{
					return Err(ImapError::RESOURCE_LIMIT);
				}
				ImapMailContentType::Text(text)
			},
			ImapMailContentType::None => ImapMailContentType::None,
		};
		mailData.parts.clear();
		return Ok(());
	}

	fn html_sanitize(html: &str, parts: &[Attachment]) -> Result<String, ImapError>
	{
		let inlineParts = Arc::new(Self::inlineParts_get(parts));
		let inlinePartsFilter = inlineParts.clone();
		let renderedInlineBytes = Arc::new(AtomicUsize::new(0));
		let renderedInlineBytesFilter = renderedInlineBytes.clone();
		let styleProperties = [
			"background", "background-color", "background-image", "background-position", "background-repeat", "background-size",
			"border", "border-bottom", "border-collapse", "border-color", "border-left", "border-radius", "border-right",
			"border-spacing", "border-style", "border-top", "border-width", "box-sizing", "color", "display", "font-family",
			"font-size", "font-style", "font-weight", "height", "line-height", "list-style-type", "margin", "margin-bottom",
			"margin-left", "margin-right", "margin-top", "max-height", "max-width", "min-height", "min-width", "overflow",
			"padding", "padding-bottom", "padding-left", "padding-right", "padding-top", "text-align", "text-decoration",
			"vertical-align", "white-space", "width", "word-break", "word-wrap",
		].into_iter().collect::<HashSet<_>>();
		let mut sanitizer = Builder::default();
		sanitizer
			.add_tags(&["tfoot"])
			.add_generic_attributes(&["dir","style"])
			.filter_style_properties(styleProperties)
			.add_url_schemes(&["cid","data"])
			.url_relative(UrlRelative::Deny)
			.set_tag_attribute_value("a","target","_blank")
			.attribute_filter(move |element,attribute,value| {
				if (element == "img" && attribute == "src")
				{
					if let Some(contentId) = Self::cidName_get(value)
					{
						let dataUrl = inlinePartsFilter.get(&contentId)?;
						let accepted = renderedInlineBytesFilter.fetch_update(
							Ordering::Relaxed,
							Ordering::Relaxed,
							|current| current.checked_add(dataUrl.len())
								.filter(|next| *next <= ImapLimits::MAIL_RENDERED_INLINE_MAXIMUM_BYTES),
						).is_ok();
						return accepted.then(|| Cow::Owned(dataUrl.clone()));
					}
					if (Self::dataImage_isAllowed(value))
					{
						return Some(Cow::Borrowed(value));
					}
				}
				if (Self::cidName_get(value).is_some())
				{
					return None;
				}
				if (value.trim_start().get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:")))
				{
					return None;
				}
				return Some(Cow::Borrowed(value));
			});

		let sanitized = sanitizer.clean(html).to_string();
		if (sanitized.len() > ImapLimits::MAIL_RENDERED_CONTENT_MAXIMUM_BYTES)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		return Ok(sanitized);
	}

	fn htmlText_get(html: &str) -> String
	{
		let mut text = String::with_capacity(html.len());
		let mut inTag = false;
		let mut quote = None;
		for character in html.chars()
		{
			if (!inTag && character == '<')
			{
				inTag = true;
				quote = None;
				continue;
			}
			if (inTag)
			{
				if let Some(activeQuote) = quote
				{
					if (character == activeQuote) {quote = None;}
				}
				else if (matches!(character,'\'' | '"'))
				{
					quote = Some(character);
				}
				else if (character == '>')
				{
					inTag = false;
					text.push(' ');
				}
				continue;
			}
			text.push(character);
		}
		let text = text.replace("&nbsp;"," ")
			.replace("&amp;","&")
			.replace("&lt;","<")
			.replace("&gt;",">")
			.replace("&quot;","\"")
			.replace("&#39;","'");
		return text.split_whitespace().collect::<Vec<_>>().join(" ");
	}

	fn inlineParts_get(parts: &[Attachment]) -> HashMap<String,String>
	{
		let mut result = HashMap::new();
		let mut encodedBytes = 0usize;
		for part in parts
		{
			let Some(contentId) = part.content_id.as_ref()
			else
			{
				continue;
			};
			let Some(contentType) = Self::inlineMime_get(&part.content_type)
			else
			{
				continue;
			};
			let encodedLength = part.data.len().saturating_add(2) / 3 * 4;
			let dataUrlLength = encodedLength.saturating_add(contentType.len()).saturating_add(13);
			if (encodedBytes.saturating_add(dataUrlLength) > ImapLimits::MAIL_RENDERED_INLINE_MAXIMUM_BYTES)
			{
				continue;
			}
			let contentId = contentId.trim().trim_matches(['<','>']).to_ascii_lowercase();
			if (contentId.is_empty())
			{
				continue;
			}
			let dataUrl = format!("data:{};base64,{}",contentType,Base64::encode_string(&part.data));
			encodedBytes = encodedBytes.saturating_add(dataUrl.len());
			result.entry(contentId).or_insert(dataUrl);
		}
		return result;
	}

	fn inlineMime_get(contentType: &str) -> Option<&'static str>
	{
		return match contentType.trim().to_ascii_lowercase().as_str()
		{
			"image/png" => Some("image/png"),
			"image/jpeg" | "image/jpg" => Some("image/jpeg"),
			"image/gif" => Some("image/gif"),
			"image/webp" => Some("image/webp"),
			"image/avif" => Some("image/avif"),
			"image/bmp" => Some("image/bmp"),
			"image/x-icon" | "image/vnd.microsoft.icon" => Some("image/x-icon"),
			_ => None,
		};
	}

	fn cidName_get(value: &str) -> Option<String>
	{
		let value = value.trim();
		if (!value.get(..4).is_some_and(|prefix| prefix.eq_ignore_ascii_case("cid:")))
		{
			return None;
		}
		let contentId = value.get(4..)?.trim().trim_matches(['<','>']);
		return (!contentId.is_empty()).then(|| contentId.to_ascii_lowercase());
	}

	fn dataImage_isAllowed(value: &str) -> bool
	{
		let value = value.trim_start();
		return [
			"data:image/png;base64,",
			"data:image/jpeg;base64,",
			"data:image/gif;base64,",
			"data:image/webp;base64,",
			"data:image/avif;base64,",
			"data:image/bmp;base64,",
			"data:image/x-icon;base64,",
		].iter().any(|prefix| {
			return value.get(..prefix.len()).is_some_and(|valuePrefix| valuePrefix.eq_ignore_ascii_case(prefix));
		});
	}

	fn attachment_apply(mailData: &mut ImapMail, body: &ParsedMail) -> Result<(), ImapError>
	{
		let disposition = body.get_content_disposition();
		let isAttachment = disposition.disposition == DispositionType::Attachment;
		let isInline = disposition.disposition == DispositionType::Inline;
		if (!isAttachment && !isInline)
		{
			return Ok(());
		}
		if (mailData.parts.len().saturating_add(mailData.attachement.len()) >= ImapLimits::ATTACHMENT_MAXIMUM)
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		let Ok(data) = body.get_body_raw()
		else
		{
			return Ok(());
		};
		let filename = disposition.params.get("filename").cloned();
		let contentType = body.ctype.mimetype.clone();
		let contentId = body.headers.get_first_value("Content-ID")
			.map(|contentId| contentId.trim().trim_start_matches('<').trim_end_matches('>').to_string());
		if (filename.as_ref().is_some_and(|filename| {
				return filename.len() > ImapLimits::ATTACHMENT_FILENAME_MAXIMUM_BYTES
					|| filename.chars().any(char::is_control);
			})
			|| contentType.is_empty()
			|| contentType.len() > ImapLimits::ATTACHMENT_MIME_MAXIMUM_BYTES
			|| !contentType.is_ascii()
			|| contentType.chars().any(char::is_control)
			|| contentId.as_ref().is_some_and(|contentId| {
				return contentId.len() > ImapLimits::ATTACHMENT_CONTENT_ID_MAXIMUM_BYTES
					|| contentId.chars().any(char::is_control);
			}))
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		let attachmentBytes = mailData.parts.iter().chain(mailData.attachement.iter())
			.fold(0usize, |total, attachment| total.saturating_add(attachment.data.len()));
		Self::attachmentSize_require(attachmentBytes,data.len())?;
		let attachment = Attachment {
			filename,
			content_type: contentType,
			content_id: contentId,
			data,
		};
		if (isInline)
		{
			let duplicate = attachment.content_id.as_ref().is_some_and(|contentId| {
				return mailData.parts.iter().any(|part| part.content_id.as_ref() == Some(contentId));
			});
			if (!duplicate)
			{
				mailData.parts.push(attachment);
			}
		}
		else
		{
			let duplicate = attachment.filename.as_ref().is_some_and(|filename| {
				return mailData.attachement.iter().any(|part| part.filename.as_ref() == Some(filename));
			});
			if (!duplicate)
			{
				mailData.attachement.push(attachment);
			}
		}
		return Ok(());
	}

	fn attachmentSize_require(currentBytes: usize, incomingBytes: usize) -> Result<(), ImapError>
	{
		if (incomingBytes > ImapLimits::ATTACHMENT_INDIVIDUAL_MAXIMUM_BYTES
			|| incomingBytes > ImapLimits::ATTACHMENT_TOTAL_MAXIMUM_BYTES.saturating_sub(currentBytes))
		{
			return Err(ImapError::RESOURCE_LIMIT);
		}
		return Ok(());
	}
}

#[cfg(test)]
mod tests
{
	use std::io::Cursor;
	use std::sync::{Arc,Mutex};

	use super::*;

	#[derive(Debug)]
	struct RecordingStream
	{
		responses: Cursor<Vec<u8>>,
		commands: Arc<Mutex<Vec<u8>>>,
	}

	impl RecordingStream
	{
		fn new(responses: Vec<u8>) -> (Self,Arc<Mutex<Vec<u8>>>)
		{
			let commands = Arc::new(Mutex::new(Vec::new()));
			return (Self {responses: Cursor::new(responses), commands: commands.clone()},commands);
		}
	}

	impl Read for RecordingStream
	{
		fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize>
		{
			return self.responses.read(buffer);
		}
	}

	impl Write for RecordingStream
	{
		fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize>
		{
			self.commands.lock().unwrap().extend_from_slice(buffer);
			return Ok(buffer.len());
		}

		fn flush(&mut self) -> std::io::Result<()>
		{
			return Ok(());
		}
	}

	struct MailboxSyncFixture;

	impl MailboxSyncFixture
	{
		fn fetchResponse_get(sequence: u32, uid: u32, subject: &str) -> String
		{
			let header = format!(
				"Subject: {}\r\nFrom: sender@example.com\r\nTo: receiver@example.com\r\n\r\n",
				subject,
			);
			return format!(
				"* {} FETCH (UID {} INTERNALDATE \"09-Aug-2026 10:00:00 +0000\" BODY[HEADER.FIELDS (SUBJECT FROM TO)] {{{}}}\r\n{})\r\n",
				sequence,
				uid,
				header.len(),
				header,
			);
		}

		fn responses_get() -> Vec<u8>
		{
			return format!(
				concat!(
					"a1 OK Logged in\r\n",
					"* FLAGS (\\Seen)\r\n",
					"* 2 EXISTS\r\n",
					"* 0 RECENT\r\n",
					"* OK [UIDVALIDITY 42] UIDs valid\r\n",
					"a2 OK [READ-WRITE] Select completed\r\n",
					"* SEARCH 7 8\r\n",
					"a3 OK Search completed\r\n",
					"{}{}",
					"a4 OK Fetch completed\r\n",
				),
				Self::fetchResponse_get(1,7,"Seven"),
				Self::fetchResponse_get(2,8,"Eight"),
			).into_bytes();
		}

		fn unchangedResponses_get() -> Vec<u8>
		{
			return concat!(
				"a1 OK Logged in\r\n",
				"* FLAGS (\\Seen)\r\n",
				"* 1 EXISTS\r\n",
				"* 0 RECENT\r\n",
				"* OK [UIDVALIDITY 42] UIDs valid\r\n",
				"a2 OK [READ-WRITE] Select completed\r\n",
				"* SEARCH 7\r\n",
				"a3 OK Search completed\r\n",
			).as_bytes().to_vec();
		}

		fn unselectableThenSelectableResponses_get() -> Vec<u8>
		{
			return concat!(
				"a1 OK Logged in\r\n",
				"a2 NO Mailbox is not selectable\r\n",
				"* FLAGS (\\Seen)\r\n",
				"* 1 EXISTS\r\n",
				"* 0 RECENT\r\n",
				"* OK [UIDVALIDITY 42] UIDs valid\r\n",
				"a3 OK [READ-WRITE] Select completed\r\n",
				"* SEARCH 7\r\n",
				"a4 OK Search completed\r\n",
			).as_bytes().to_vec();
		}

		fn seenResponses_get() -> Vec<u8>
		{
			return concat!(
				"a1 OK Logged in\r\n",
				"* FLAGS (\\Seen)\r\n",
				"* 1 EXISTS\r\n",
				"* 0 RECENT\r\n",
				"* OK [UIDVALIDITY 42] UIDs valid\r\n",
				"a2 OK [READ-WRITE] Select completed\r\n",
				"a3 OK Store completed\r\n",
			).as_bytes().to_vec();
		}

		fn aiContentResponses_get() -> Vec<u8>
		{
			let body = "Appointment body";
			return format!(
				concat!(
					"a1 OK Logged in\r\n",
					"* FLAGS (\\Seen)\r\n",
					"* 1 EXISTS\r\n",
					"* 0 RECENT\r\n",
					"* OK [UIDVALIDITY 42] UIDs valid\r\n",
					"a2 OK [READ-WRITE] Select completed\r\n",
					"* 1 FETCH (UID 7 BODYSTRUCTURE (",
						"(\"TEXT\" \"HTML\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 40 1 NIL NIL NIL)",
						"(\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 16 1 NIL NIL NIL)",
						"(\"APPLICATION\" \"PDF\" (\"NAME\" \"file.pdf\") NIL NIL \"BASE64\" 100000 NIL (\"ATTACHMENT\" (\"FILENAME\" \"file.pdf\")) NIL)",
						" \"MIXED\" (\"BOUNDARY\" \"fixture\") NIL NIL))\r\n",
					"a3 OK Fetch completed\r\n",
					"* 1 FETCH (UID 7 BODY[2]<0> {{{}}}\r\n{})\r\n",
					"a4 OK Fetch completed\r\n",
				),
				body.len(),body,
			).into_bytes();
		}

		fn legacyCommands_get() -> String
		{
			let headerQuery = format!(
				"(FLAGS INTERNALDATE BODY.PEEK[HEADER]<0.{}>)",
				ImapLimits::HEADER_MAXIMUM_BYTES + 1,
			);
			return format!(
				concat!(
					"a2 SELECT Alerts\r\n",
					"a3 UID SEARCH UNSEEN UNKEYWORD $Junk UNKEYWORD $Spam UNDELETED UNANSWERED UNDRAFT SINCE 09-Aug-2026\r\n",
					"a4 UID FETCH 7 {}\r\n",
					"a5 UID FETCH 8 {}\r\n",
					"a6 UID FETCH 7,8 (FLAGS)\r\n",
				),
				headerQuery,
				headerQuery,
			);
		}
	}

	#[test]
	fn workBudget_tracksOnlyMostRecentUidsWithinGlobalLimit()
	{
		let mut budget = ImapWorkBudget::new();
		let results = (1..=150).collect::<HashSet<_>>();
		let uids = ImapUidSet::new(budget.trackedUids_get(results).unwrap().into_iter().collect());
		assert_eq!(uids.uids.len(), ImapLimits::MAIL_HEADER_MAXIMUM);
		assert!(uids.contains(150));
		assert!(uids.contains(51));
		assert!(!uids.contains(50));
		assert_eq!(budget.remainingHeaders,0);
	}

	#[test]
	fn workBudget_rejectsExpiredOperation()
	{
		let budget = ImapWorkBudget { deadline: Instant::now() - Duration::from_millis(1), remainingHeaders: 1 };
		assert_eq!(budget.active_require().unwrap_err(), ImapError::RESOURCE_LIMIT);
	}

	#[test]
	fn uidSet_compactsConsecutiveValues()
	{
		let uids = ImapUidSet::new(vec![10,2,1,3,8,9,5,5]);
		assert_eq!(uids.sequence_get(),"1:3,5,8:10");
	}

	#[test]
	fn mailboxDelta_rediscoversOldUnreadAndScopesRemovedUids()
	{
		let state = ImapMailboxSyncState {
			boxName: "Alerts".to_string(),
			uidValidity: Some(42),
			knownUids: vec![7,9],
		};
		let delta = ImapMailboxDelta::new(Some(&state),42,[7,8].into_iter().collect());
		assert_eq!(delta.newUids,[8].into_iter().collect());
		assert_eq!(delta.removedUids,vec![9]);

		let changedValidity = ImapMailboxDelta::new(Some(&state),43,[7].into_iter().collect());
		assert_eq!(changedValidity.newUids,[7].into_iter().collect());
		assert!(changedValidity.removedUids.is_empty());
	}

	#[test]
	fn mailboxSync_batchesHeadersAndBeatsLegacyBudget()
	{
		let (stream,commands) = RecordingStream::new(MailboxSyncFixture::responses_get());
		let client = imap::Client::new(stream);
		let mut session = client.login("user","password").unwrap();
		commands.lock().unwrap().clear();
		let state = ImapMailboxSyncState {
			boxName: "Alerts".to_string(),
			uidValidity: None,
			knownUids: Vec::new(),
		};
		let result = ImapProxy::mailboxSync_get(&mut session,&state,&mut ImapWorkBudget::new(),0).unwrap().unwrap();
		let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();

		assert_eq!(result.uidValidity,42);
		assert_eq!(result.mails.len(),2);
		assert_eq!(commands.lines().count(),3);
		assert_eq!(commands.matches("UID FETCH").count(),1);
		assert!(commands.contains("UID FETCH 7:8"));
		assert!(commands.contains("HEADER.FIELDS (SUBJECT FROM TO)"));
		assert!(!commands.contains("LIST"));
		assert!(!commands.contains("FLAGS"));
		assert!(!commands.contains("SINCE"));
		let legacyCommands = MailboxSyncFixture::legacyCommands_get();
		assert_eq!(legacyCommands.lines().count(),5);
		assert!(commands.len() < legacyCommands.len());
	}

	#[test]
	fn mailboxSyncWithoutNewUidUsesOnlySelectAndSearch()
	{
		let (stream,commands) = RecordingStream::new(MailboxSyncFixture::unchangedResponses_get());
		let client = imap::Client::new(stream);
		let mut session = client.login("user","password").unwrap();
		commands.lock().unwrap().clear();
		let state = ImapMailboxSyncState {
			boxName: "Alerts".to_string(),
			uidValidity: Some(42),
			knownUids: vec![7],
		};

		let result = ImapProxy::mailboxSync_get(&mut session,&state,&mut ImapWorkBudget::new(),0).unwrap().unwrap();
		let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();

		assert!(result.mails.is_empty());
		assert!(result.removedUids.is_empty());
		assert_eq!(commands.lines().count(),2);
		assert!(!commands.contains("UID FETCH"));
	}

	#[test]
	fn mailboxSyncSkipsMailboxRejectedBySelectAndContinuesSession()
	{
		Htrace::htracer::HTracer::globalContext_set(Htrace::components::context::Context::default());
		let (stream,commands) = RecordingStream::new(MailboxSyncFixture::unselectableThenSelectableResponses_get());
		let client = imap::Client::new(stream);
		let mut session = client.login("user","password").unwrap();
		commands.lock().unwrap().clear();
		let rejectedState = ImapMailboxSyncState {
			boxName: "Container".to_string(),
			uidValidity: None,
			knownUids: Vec::new(),
		};
		let acceptedState = ImapMailboxSyncState {
			boxName: "Alerts".to_string(),
			uidValidity: Some(42),
			knownUids: vec![7],
		};

		let rejected = ImapProxy::mailboxSync_get(&mut session,&rejectedState,&mut ImapWorkBudget::new(),0).unwrap();
		let accepted = ImapProxy::mailboxSync_get(&mut session,&acceptedState,&mut ImapWorkBudget::new(),1).unwrap();
		let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();

		assert!(rejected.is_none());
		assert!(accepted.is_some());
		assert_eq!(commands.lines().count(),3);
		assert!(commands.contains("SELECT Container") || commands.contains("SELECT \"Container\""),"{}",commands);
		assert!(commands.contains("SELECT Alerts") || commands.contains("SELECT \"Alerts\""),"{}",commands);
		assert_eq!(commands.matches("UID SEARCH").count(),1);
		assert!(!commands.contains("UID FETCH"));
	}

	#[test]
	fn mailSeenStoreUsesMailboxUidValidityAndSilentFlagUpdate()
	{
		let (stream,commands) = RecordingStream::new(MailboxSyncFixture::seenResponses_get());
		let client = imap::Client::new(stream);
		let mut session = client.login("user","password").unwrap();
		commands.lock().unwrap().clear();
		let key = ImapMailKey {boxName: "Alerts".to_string(),uidValidity: 42,uid: 7};

		ImapProxy::mailSeenInSession_set(&mut session,&key,&ImapWorkBudget::new()).unwrap();
		let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();

		assert_eq!(commands.lines().count(),2);
		assert!(commands.contains("SELECT Alerts") || commands.contains("SELECT \"Alerts\""),"{}",commands);
		assert!(commands.contains("UID STORE 7 +FLAGS.SILENT (\\Seen)"),"{}",commands);
	}

	#[test]
	fn mailSeenStoreRejectsChangedUidValidityBeforeStore()
	{
		let mut responses = MailboxSyncFixture::seenResponses_get();
		let storeResponseStart = responses.windows("a3 OK Store completed\r\n".len())
			.position(|window| window == b"a3 OK Store completed\r\n")
			.unwrap();
		responses.truncate(storeResponseStart);
		let (stream,commands) = RecordingStream::new(responses);
		let client = imap::Client::new(stream);
		let mut session = client.login("user","password").unwrap();
		commands.lock().unwrap().clear();
		let key = ImapMailKey {boxName: "Alerts".to_string(),uidValidity: 41,uid: 7};

		let error = ImapProxy::mailSeenInSession_set(&mut session,&key,&ImapWorkBudget::new()).unwrap_err();
		let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();

		assert_eq!(error,ImapError::MAIL_NOT_FOUND);
		assert_eq!(commands.lines().count(),1);
		assert!(!commands.contains("UID STORE"));
	}

	#[test]
	fn aiMailContentFetchesOnlyPreferredBoundedTextPart()
	{
		let (stream,commands) = RecordingStream::new(MailboxSyncFixture::aiContentResponses_get());
		let client = imap::Client::new(stream);
		let mut session = client.login("user","password").unwrap();
		commands.lock().unwrap().clear();
		let key = ImapMailKey {boxName: "Alerts".to_string(),uidValidity: 42,uid: 7};

		let content = ImapProxy::mailAiContentFromSession_get(&mut session,&key,&ImapWorkBudget::new()).unwrap();
		let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();

		assert_eq!(content,"Appointment body");
		assert_eq!(commands.lines().count(),3);
		assert_eq!(commands.matches("UID FETCH").count(),2);
		assert!(commands.contains("BODYSTRUCTURE"),"{}",commands);
		assert!(commands.contains("BODY.PEEK[2]"),"{}",commands);
		assert!(!commands.contains("BODY.PEEK[]"),"{}",commands);
		assert!(!commands.contains("BODY.PEEK[1]"),"{}",commands);
		assert!(!commands.contains("BODY.PEEK[3]"),"{}",commands);
	}

	#[test]
		fn aiHtmlTextDropsMarkupScriptsAndRemoteAddresses()
		{
		let sanitized = ImapMailParser::html_sanitize(
			"<script>hidden()</script><p>Appointment &amp; confirmation</p><img src=\"https://tracker.example/pixel\">",
			&[],
		).unwrap();
		let text = ImapMailParser::htmlText_get(&sanitized);

		assert_eq!(text,"Appointment & confirmation");
			assert!(!text.contains("tracker.example"));
		}

		#[test]
		fn aiMailTextIsTruncatedAtTheFinalPlaintextLimit()
		{
			let part = ImapAiPart {
				section: ImapAiPartSection::FullText,
				kind: ImapAiPartKind::Plain,
				charset: "utf-8".to_string(),
				transferEncoding: "8bit",
			};
			let content = part.decode("é".repeat(IMAP_AI_CONTENT_MAXIMUM_BYTES).as_bytes()).unwrap();

			assert!(content.len() <= IMAP_AI_CONTENT_MAXIMUM_BYTES);
			assert!(content.is_char_boundary(content.len()));
			assert!(content.ends_with("[WebHome: email content truncated at 64 KiB]"));
		}

	fn nestedMail_get(depth: usize) -> String
	{
		let mut raw = String::new();
		for level in 0..depth
		{
			raw.push_str(&format!("cOnTent-Type: multipart/mixed; boundary=b{level}x\r\n\r\n--b{level}x\r\n"));
		}
		return raw + "\r\nend";
	}

	#[test]
	fn imapStream_stopsAnEndlessResponse()
	{
		let mut stream = boundedStream_get(std::io::repeat(b'a'));
		stream.remainingBytes = 100_000;
		let mut received = Vec::new();

		assert!(stream.read_to_end(&mut received).is_err());
		assert_eq!(received.len(),100_000);
	}

	struct ChunkedReader
	{
		content: Cursor<Vec<u8>>,
		chunkBytes: usize,
	}

	impl Read for ChunkedReader
	{
		fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize>
		{
			let length = buffer.len().min(self.chunkBytes);
			return self.content.read(&mut buffer[..length]);
		}
	}

	const GREETING: &str = "* OK ready\r\n";

	fn boundedStream_get<T>(stream: T) -> BoundedImapStream<T>
	{
		return BoundedImapStream::new(stream,Instant::now() + ImapLimits::OPERATION_TIMEOUT);
	}

	/// Same verdict expected whatever the way the bytes are split over the reads.
	fn responses_areAccepted(responses: &str) -> bool
	{
		let verdicts = [1,7,8 * 1024].map(|chunkBytes| {
			let content = Cursor::new(responses.as_bytes().to_vec());
			let mut received = Vec::new();
			let result = boundedStream_get(ChunkedReader {content,chunkBytes}).read_to_end(&mut received);
			assert!(result.is_err() || received == responses.as_bytes());
			return result.is_ok();
		});
		assert!(verdicts.iter().all(|verdict| *verdict == verdicts[0]));
		return verdicts[0];
	}

	fn nestedStructure_get(depth: usize) -> String
	{
		return format!("* 1 FETCH (BODYSTRUCTURE {}","(".repeat(depth));
	}

	#[test]
	fn imapStream_refusesNestedStructures()
	{
		// The list of the response itself is the first level.
		let maximum = ImapLimits::RESPONSE_DEPTH_MAXIMUM - 1;
		assert!(responses_areAccepted(&format!("{GREETING}{}",nestedStructure_get(maximum))));
		assert!(!responses_areAccepted(&format!("{GREETING}{}",nestedStructure_get(maximum + 1))));
		// One level for each line.
		assert!(!responses_areAccepted(&format!("{GREETING}* 1 FETCH (BODYSTRUCTURE {}","({0}\r\n ".repeat(1_000))));
	}

	#[test]
	fn imapStream_doesNotLetTheServerHideANesting()
	{
		let attack = nestedStructure_get(100_000);
		for hiding in [
			// The greeting is never parsed.
			"* 1 FETCH (BODY[] {200000}\r\n",
			"* OK it's \"\r\n",
			"* OK ready\r\n* OK it's \"\r\n",
			"* OK ready\r\n* OK text {200000}\r\n",
			"* OK ready\r\n* ok text ( {200000}\r\n",
			"* OK ready\r\na1 OK text {200000}\r\n",
			"* OK ready\r\n+ {200000}\r\n",
			// These literals are read by the parser, which then finds a new response inside the second one.
			"* OK ready\r\n* OK [BADCHARSET ({29}\r\n* 1 FETCH (BODY[] {200000}\r\n)]\r\n",
			"* OK ready\r\n* LIST () \"/\" {29}\r\n* 1 FETCH (BODY[] {200000}\r\n\r\n",
			"* OK ready\r\n* 1 FETCH (BODY[] \"{200000}\"\r\n",
			"* OK ready\r\n* 1 FETCH (BODY[] \"\\\"{200000}\r\n",
			"* OK ready\r\n* 1 FETCH (BODY[] {200000}\n",
			"* OK ready\r\n* 1 FETCH (BODY[] {4294967296}\r\n",
			"* OK ready\r\n* 1 FETCH (BODY[] {2}\r\nab)\r\n",
		]
		{
			assert!(!responses_areAccepted(&format!("{hiding}{attack}")),"{hiding}");
		}
	}

	#[test]
	fn imapStream_acceptsAnyParenthesisInContents()
	{
		let body = format!("{}\r\n* 1 FETCH ({}\r\nit's \" {{5}}\r\n","(".repeat(100_000),"(".repeat(100));
		for responses in [
			format!("* 1 FETCH (UID 7 RFC822.SIZE 9 BODY[]<0> {{{}}}\r\n{body})\r\n* 2 FETCH (UID 8)\r\n",body.len()),
			format!("* 1 FETCH (ENVELOPE (\"{}\\\"{}\\\\\" NIL))\r\n","(".repeat(100),"(".repeat(100)),
			format!("* LIST () \"/\" {{100}}\r\n{}\r\n","(".repeat(100)),
			"* OK sorry :( it's \"\r\n".repeat(1_000),
			"* LIST () \"/\" \"a(\"\r\n* 1 EXISTS\r\na1 OK done (\r\n\r\n".repeat(1_000),
		]
		{
			assert!(responses_areAccepted(&format!("{GREETING}{responses}")),"{}",&responses[..40]);
		}
	}

	/// Replays the reading loop of the client: each time it starts a new response, the scanner has to agree.
	#[test]
	fn imapStream_scannerFollowsTheParser()
	{
		const TOKENS: [&str; 34] = [
			"* ","1 FETCH (","1 FETCH (BODYSTRUCTURE (","BODY[] ","UID 7","ENVELOPE (","FLAGS (","LIST () \"/\" ","ID (","STATUS a (",
			"OK ","NO","ok [BADCHARSET (","OK [ALERT] ","a1 ","+ ","(","(","(",")",")","\"","\"a\"","\\","{0}\r\n","{3}\r\n","{12}\r\n",
			"{9","}","\r\n",")\r\n","\n"," ","NIL",
		];
		let mut random = 0x9e37_79b9_7f4a_7c15u64;
		let mut synchronizedResponses = 0;
		let mut finishedLiterals = 0;
		for _ in 0..150_000
		{
			let mut content = Vec::new();
			for index in 0..24
			{
				random ^= random << 13;
				random ^= random >> 7;
				random ^= random << 17;
				content.extend_from_slice(if (index == 0) {"* "} else {TOKENS[(random >> 32) as usize % TOKENS.len()]}.as_bytes());
			}
			let mut scanner = ImapResponseScanner::new();
			assert!(scanner.bytes_accept(GREETING.as_bytes()));
			let mut responseStart = 0;
			let mut position = 0;
			for line in content.split_inclusive(|byte| *byte == b'\n').filter(|line| line.ends_with(b"\n"))
			{
				position += line.len();
				if (!scanner.bytes_accept(line))
				{
					break;
				}
				match imap_proto::parser::parse_response(&content[responseStart..position])
				{
					Ok(_) =>
					{
						assert!(matches!(scanner.state,ImapResponseState::Start),"{:?}",String::from_utf8_lossy(&content));
						finishedLiterals += usize::from(content[responseStart..position].contains(&b'{'));
						synchronizedResponses += 1;
						responseStart = position;
					},
					Err(error) if format!("{error:?}").starts_with("Incomplete") =>
					{
						assert!(!matches!(scanner.state,ImapResponseState::Start),"{:?}",String::from_utf8_lossy(&content));
					},
					Err(_) => break,
				}
			}
		}
		assert!(synchronizedResponses > 1_000,"{synchronizedResponses}");
		assert!(finishedLiterals > 10,"{finishedLiterals}");
	}

	#[test]
	fn imapClient_survivesNestedStructures()
	{
		let extensions = |depth: usize| format!(
			"* 1 FETCH (UID 7 BODYSTRUCTURE (\"A\" \"B\" NIL NIL NIL \"7BIT\" 1 NIL NIL NIL NIL {}1{}))\r\na1 OK done\r\n",
			"(".repeat(depth),
			")".repeat(depth),
		);
		let login_get = |responses: String| {
			let (stream,_) = RecordingStream::new(format!("{GREETING}{responses}").into_bytes());
			let mut client = imap::Client::new(boundedStream_get(stream));
			client.read_greeting()?;
			return client.login("user","password").map(|_| ()).map_err(|error| error.0);
		};

		// Default stack of the threads which run the IMAP operations.
		std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(move || {
			let multiparts = ImapLimits::RESPONSE_DEPTH_MAXIMUM - 1;
			assert!(login_get(extensions(ImapLimits::RESPONSE_DEPTH_MAXIMUM - 2)).is_ok());
			assert!(login_get(format!("{}\r\na1 OK done\r\n",nestedStructure_get(multiparts))).is_err());
			// The parser needs more stack for these than for any other part.
			let message = "(\"MESSAGE\" \"RFC822\" NIL NIL NIL \"7BIT\" 1 (NIL NIL NIL NIL NIL NIL NIL NIL NIL NIL) ";
			assert!(login_get(format!("* 1 FETCH (BODYSTRUCTURE {}\r\n",message.repeat(multiparts - 1))).is_err());
			assert!(matches!(
				login_get(format!("* 1 FETCH (BODYSTRUCTURE {}\r\n",message.repeat(100_000))),
				Err(Error::Io(_)),
			));
			assert!(matches!(login_get(extensions(1_000_000)),Err(Error::Io(_))));
			assert!(matches!(login_get(nestedStructure_get(1_000_000) + "\r\n"),Err(Error::Io(_))));
		}).unwrap().join().unwrap();
	}

	#[test]
	fn imapSession_isNotReadAgainAfterAnUnreadableResponse()
	{
		let responses = format!(
			"{GREETING}a1 OK Logged in\r\n* 1 FETCH (UNKNOWN {{200000}}\r\n{}\r\n",
			nestedStructure_get(100_000),
		);
		let (stream,commands) = RecordingStream::new(responses.into_bytes());
		let mut client = imap::Client::new(boundedStream_get(stream));
		client.read_greeting().unwrap();
		let mut session = client.login("user","password").map_err(|error| error.0).unwrap();
		let result = session.select("Alerts");
		assert!(result.is_err());
		ImapProxy::session_close(session,result.is_ok());

		assert!(!String::from_utf8(commands.lock().unwrap().clone()).unwrap().contains("LOGOUT"));
	}

	#[test]
	fn imapStream_stopsASlowServerAtTheDeadline()
	{
		struct DrippingReader;

		impl Read for DrippingReader
		{
			fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize>
			{
				std::thread::sleep(Duration::from_millis(5));
				buffer[0] = b'a';
				return Ok(1);
			}
		}

		let mut stream = BoundedImapStream::new(DrippingReader,Instant::now() + Duration::from_millis(50));
		let error = stream.read_to_end(&mut Vec::new()).unwrap_err();
		assert_eq!(error.kind(),std::io::ErrorKind::TimedOut);
	}

	/// Decoding these megabytes would take hours: this delay only tells it from a finished work.
	fn finished_require<Output: Send + 'static>(work: impl FnOnce() -> Output + Send + 'static) -> Output
	{
		let (sender,receiver) = std::sync::mpsc::channel();
		std::thread::spawn(move || sender.send(work()));
		return receiver.recv_timeout(Duration::from_secs(120)).unwrap();
	}

	fn oversizedValue_get() -> String
	{
		return "=?".repeat(4 * 1024 * 1024);
	}

	#[test]
	fn mailContent_staysReadableWithAnOversizedSubject()
	{
		let mail = finished_require(|| {
			let raw = format!(
				"Subject: {}\r\nFrom: sender@example.com\r\nTo: receiver@example.com\r\nContent-Type: text/plain\r\n\r\nreadable",
				oversizedValue_get(),
			);
			let responses = format!(
				concat!(
					"{}a1 OK Logged in\r\n",
					"* OK [UIDVALIDITY 42] UIDs valid\r\n",
					"a2 OK [READ-WRITE] Select completed\r\n",
					"* 1 FETCH (UID 7 RFC822.SIZE {} BODY[]<0> {{{}}}\r\n{})\r\n",
					"a3 OK Fetch completed\r\n",
				),
				GREETING,raw.len(),raw.len(),raw,
			);
			let (stream,_) = RecordingStream::new(responses.into_bytes());
			let mut client = imap::Client::new(boundedStream_get(stream));
			client.read_greeting().unwrap();
			let mut session = client.login("user","password").map_err(|error| error.0).unwrap();
			let key = ImapMailKey {boxName: "Alerts".to_string(),uidValidity: 42,uid: 7};
			return ImapProxy::mailContentFromSession_get(&mut session,&key,&ImapWorkBudget::new()).unwrap();
		});

		assert!(mail.subject.is_none());
		assert_eq!((mail.from.as_str(),mail.to.as_str()),("sender@example.com","receiver@example.com"));
		assert!(matches!(mail.content,ImapMailContentType::Text(ref text) if text == "readable"));
	}

	#[test]
	fn mailboxSync_keepsMailsWhoseHeadersAreCut()
	{
		let header = format!("From: sender@example.com\r\nSubject: a\r\n {}",oversizedValue_get());
		let header = &header[..=ImapLimits::HEADER_MAXIMUM_BYTES];
		let responses = format!(
			concat!(
				"{}a1 OK Logged in\r\n",
				"* 1 FETCH (UID 7 BODY[HEADER.FIELDS (SUBJECT FROM TO)]<0> {{{}}}\r\n{})\r\n",
				"a2 OK Fetch completed\r\n",
			),
			GREETING,header.len(),header,
		);
		let (stream,_) = RecordingStream::new(responses.into_bytes());
		let mut client = imap::Client::new(boundedStream_get(stream));
		client.read_greeting().unwrap();
		let mut session = client.login("user","password").map_err(|error| error.0).unwrap();
		let mails = ImapMailParser::headers_get(&mut session,[7].into(),&mut ImapWorkBudget::new(),0).unwrap();

		assert_eq!(mails.len(),1);
		assert_eq!(mails[0].from,"sender@example.com");
		assert!(mails[0].subject.is_none());
	}

	#[test]
	fn mailParser_removesOversizedHeadersFromEveryPart()
	{
		let limits = [
			("Subject",ImapLimits::MAIL_HEADER_VALUE_MAXIMUM_BYTES),
			("Date",ImapLimits::MAIL_HEADER_VALUE_MAXIMUM_BYTES),
			("content-transfer-encoding",ImapLimits::MAIL_MIME_HEADER_VALUE_MAXIMUM_BYTES),
			("Content-Disposition",ImapLimits::MAIL_MIME_HEADER_VALUE_MAXIMUM_BYTES),
			("Content-ID",ImapLimits::MAIL_MIME_HEADER_VALUE_MAXIMUM_BYTES),
		];
		for (size,isKept) in [(0,true),(1,false)]
		{
			let headers = limits.iter().map(|(name,maximum)| format!("{name}: {}\r\n","a".repeat(maximum + size))).collect::<String>();
			let raw = format!(
				"{headers}Content-Type: multipart/mixed; boundary=a\r\n\r\n--a\r\n{headers}Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n{headers}\r\nbody",
			);
			let parsed = ImapMailParser::mail_parse(raw.as_bytes()).unwrap();
			let inner = &parsed.subparts[0].subparts[0];
			assert_eq!(inner.get_body().unwrap(),"body");
			for part in [&parsed,&parsed.subparts[0],inner]
			{
				for (name,_) in limits
				{
					assert_eq!(part.headers.get_first_value(name).is_some(),isKept,"{name}");
				}
			}
		}
	}

	#[test]
	fn mailParser_boundsPartsAndBoundaries()
	{
		let parts_get = |boundary: &str,count: usize| format!(
			"Content-Type: multipart/mixed; boundary={boundary}\r\n\r\n{}",
			format!("--{}\n",boundary.trim_matches('"')).repeat(count),
		);
		for boundary in ["\"\"","-","part"]
		{
			assert!(ImapMailParser::mail_parse(parts_get(boundary,ImapLimits::MAIL_DELIMITER_MAXIMUM).as_bytes()).is_ok());
			assert!(matches!(
				ImapMailParser::mail_parse(parts_get(boundary,ImapLimits::MAIL_DELIMITER_MAXIMUM + 1).as_bytes()),
				Err(ImapError::RESOURCE_LIMIT),
			));
		}

		let accepted = "b".repeat(ImapLimits::MAIL_BOUNDARY_MAXIMUM_BYTES);
		assert_eq!(ImapMailParser::mail_parse((parts_get(&accepted,3) + "end").as_bytes()).unwrap().subparts.len(),3);
		let half = "b".repeat(ImapLimits::MAIL_BOUNDARY_MAXIMUM_BYTES / 2 + 1);
		for parameters in [
			format!("boundary={accepted}b"),
			format!("\r\n boundary=\"{accepted}b\""),
			format!("boundary*0={half};\r\n\tboundary*1={half}"),
			format!("boundary*0*=utf-8''{half}; boundary*1*={half}"),
			format!("=?utf-8?Q?boundary=3D{accepted}b?="),
			format!("name={}","n".repeat(ImapLimits::MAIL_MIME_HEADER_VALUE_MAXIMUM_BYTES)),
		]
		{
			for raw in [
				format!("Subject: a\r\ncontent-type: multipart/mixed; {parameters}\r\n\r\nbody"),
				format!("Content-Type: multipart/mixed; boundary=a\r\n\r\n--a\r\nContent-Type: multipart/mixed; {parameters}\r\n\r\nbody"),
			]
			{
				assert!(matches!(ImapMailParser::mail_parse(raw.as_bytes()),Err(ImapError::RESOURCE_LIMIT)),"{parameters}");
			}
		}
	}

	fn repeatedMultiparts_get(contentType: &str, count: usize, body: &str) -> String
	{
		return format!("Content-Type:{contentType}\r\n\r\n--b\r\n").repeat(count) + body;
	}

	#[test]
	fn mailParser_boundsTheSearchOfNestedBoundaries()
	{
		let dashes = "-".repeat(998) + "\r\n";
		let body = &dashes.repeat(ImapLimits::MAIL_CONTENT_MAXIMUM_BYTES / dashes.len() - 100);
		for count in [23,250]
		{
			let attack = (0..count)
				.map(|level| format!("{}{level:03}","-".repeat(67)))
				.map(|boundary| format!("Content-Type: multipart/mixed; boundary={boundary}\r\n\r\n--{boundary}\r\n"))
				.collect::<String>() + body;
			assert!(attack.len() <= ImapLimits::MAIL_CONTENT_MAXIMUM_BYTES);
			assert!(matches!(ImapMailParser::mail_parse(attack.as_bytes()),Err(ImapError::RESOURCE_LIMIT)));
		}
	}

	#[test]
	fn mailParser_countsTheSameMultipartsAsMailparse()
	{
		let body = "a".repeat(2 * 1024 * 1024);
		let mut splitCount = 0;
		for contentType in [
			" multipart/mixed; boundary=b",
			"MULTIPART/Mixed; BOUNDARY=\"b\"",
			"\r\n\tmultipart/mixed;\r\n boundary=b",
			"   multipart/unknown (comment); boundary=b",
			" =?utf-8?Q?multipart/mixed?= ; boundary=b",
			" =?utf-8?B?bXVsdGlwYXJ0L21peGVkOyBib3VuZGFyeT1i?=",
			" multipart/mixed; boundary*=utf-8''%62",
			" multipart/mixed; boundary*0=b",
			" (comment) multipart/mixed; boundary=b",
			" \"multipart/mixed\"; boundary=b",
			" multipart/mixed; name=b",
			" message/rfc822; boundary=b",
		]
		{
			let isSplit = !parse_mail(repeatedMultiparts_get(contentType,1,"a").as_bytes()).unwrap().subparts.is_empty();
			splitCount += usize::from(isSplit);
			let result = ImapMailParser::mail_parse(repeatedMultiparts_get(contentType,200,&body).as_bytes()).map(|_| ());
			assert_eq!(result.is_err(),isSplit,"{contentType}");
		}
		assert_eq!(splitCount,8);
	}

	#[test]
	fn mailParser_keepsLargeDigestsReadable()
	{
		const ATTACHED_MAXIMUM: usize = 20;

		let line = "QUJD".repeat(19) + "\r\n";
		let content = line.repeat(ImapLimits::MAIL_CONTENT_MAXIMUM_BYTES / ATTACHED_MAXIMUM / line.len() - 20);
		let attached = (0..ATTACHED_MAXIMUM).map(|index| format!(
			concat!(
				"--digest\r\nContent-Type: message/rfc822\r\nContent-Disposition: attachment; filename=\"{0}.eml\"\r\n\r\n",
				"Subject: {0}\r\nContent-Type: multipart/mixed; boundary=\"mixed{0}\"\r\n\r\n",
				"--mixed{0}\r\nContent-Type: multipart/alternative; boundary=\"text{0}\"\r\n\r\n",
				"--text{0}\r\nContent-Type: text/plain\r\n\r\ntext\r\n--text{0}--\r\n",
				"--mixed{0}\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\n{1}--mixed{0}--\r\n",
			),
			index,content,
		)).collect::<String>();
		let raw = format!(
			"Subject: digest\r\nContent-Type: multipart/mixed; boundary=digest\r\n\r\n--digest\r\nContent-Type: text/plain\r\n\r\nforwarded\r\n{attached}--digest--\r\n",
		);
		assert!(raw.len() > ImapLimits::MAIL_CONTENT_MAXIMUM_BYTES * 9 / 10 && raw.len() <= ImapLimits::MAIL_CONTENT_MAXIMUM_BYTES);

		let parsed = ImapMailParser::mail_parse(raw.as_bytes()).unwrap();
		let mut mail = ImapMail::default();
		ImapMailParser::bodyContent_apply(&mut mail,&parsed).unwrap();
		assert_eq!(mail.attachement.len(),ATTACHED_MAXIMUM);
		assert!(matches!(mail.content,ImapMailContentType::Text(ref text) if text.contains("forwarded")));
	}

	#[test]
	fn mailParser_keepsLargeMailsWithAttachmentsReadable()
	{
		let line = "QUJD".repeat(19) + "\r\n";
		let content = line.repeat(5 * 1024 * 1024 / line.len());
		let attachments = (0..3).map(|index| format!(
			"--m\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"{index}.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{content}",
		)).collect::<String>();
		let raw = format!(
			concat!(
				"Content-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\nContent-Type: multipart/related; boundary=r\r\n\r\n",
				"--r\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n",
				"--a\r\nContent-Type: text/plain\r\n\r\ntext\r\n--a\r\nContent-Type: text/html\r\n\r\n<b>html</b>\r\n--a--\r\n--r--\r\n{}--m--\r\n",
			),
			attachments,
		);

		let parsed = ImapMailParser::mail_parse(raw.as_bytes()).unwrap();
		let mut mail = ImapMail::default();
		ImapMailParser::bodyContent_apply(&mut mail,&parsed).unwrap();
		assert_eq!(mail.attachement.len(),3);
		assert!(mail.attachement.iter().all(|attachment| attachment.data.len() > 3 * 1024 * 1024));
		assert!(matches!(mail.content,ImapMailContentType::Html(ref html) if html.contains("html")));
	}

	#[test]
	fn mailParser_boundsNestedMultipartsBeforeRecursing()
	{
		let accepted = nestedMail_get(ImapLimits::MAIL_CONTENT_TYPE_MAXIMUM);
		let mut depth = 0;
		let parsed = ImapMailParser::mail_parse(accepted.as_bytes()).unwrap();
		let mut current = &parsed;
		while let Some(next) = current.subparts.first()
		{
			depth += 1;
			current = next;
		}
		assert_eq!(depth,ImapLimits::MAIL_CONTENT_TYPE_MAXIMUM);

		for depth in [ImapLimits::MAIL_CONTENT_TYPE_MAXIMUM + 1,100_000]
		{
			assert!(matches!(
				ImapMailParser::mail_parse(nestedMail_get(depth).as_bytes()),
				Err(ImapError::RESOURCE_LIMIT),
			));
		}
	}

	#[test]
	fn mailParser_extractsTextWithoutRecursiveTraversal()
	{
		let raw = concat!(
			"Content-Type: multipart/alternative; boundary=test\r\n\r\n",
			"--test\r\nContent-Type: text/plain\r\n\r\nplain body\r\n",
			"--test\r\nContent-Type: text/html\r\n\r\n<b>html body</b>\r\n",
			"--test--\r\n",
		);
		let parsed = parse_mail(raw.as_bytes()).unwrap();
		let mut mail = ImapMail::default();
		ImapMailParser::bodyContent_apply(&mut mail, &parsed).unwrap();
		assert!(matches!(mail.content, ImapMailContentType::Html(ref content) if content.contains("html body")));
	}

	#[test]
	fn mailParserSanitizesHtmlAndForcesSafeLinks()
	{
		let html = concat!(
			"<script>alert(1)</script>",
			"<img src=\"https://tracker.example/pixel\" onerror=\"alert(2)\">",
			"<a href=\"javascript:alert(3)\" target=\"_self\">bad</a>",
			"<a href=\"https://example.com\">safe</a>",
			"<div style=\"position:fixed;color:red\">text</div>",
		);

		let sanitized = ImapMailParser::html_sanitize(html,&[]).unwrap();

		assert!(!sanitized.contains("script"));
		assert!(!sanitized.contains("onerror"));
		assert!(!sanitized.contains("javascript:"));
		assert!(!sanitized.contains("position"));
		assert!(sanitized.contains("https://tracker.example/pixel"));
		assert!(sanitized.contains("href=\"https://example.com\""));
		assert!(sanitized.contains("target=\"_blank\""));
		assert!(sanitized.contains("rel=\"noopener noreferrer\""));
		assert!(sanitized.contains("color:red") || sanitized.contains("color: red"));
	}

	#[test]
	fn mailParserReplacesSafeCidAndDropsInlineBinaryFromContract()
	{
		let mut mail = ImapMail {
			content: ImapMailContentType::Html("<img src=\"CID:Logo\">".to_string()),
			parts: vec![Attachment {
				filename: None,
				content_type: "image/png".to_string(),
				content_id: Some("logo".to_string()),
				data: vec![1,2,3],
			}],
			..Default::default()
		};

		ImapMailParser::content_finalize(&mut mail).unwrap();

		assert!(mail.parts.is_empty());
		assert!(matches!(mail.content,ImapMailContentType::Html(ref html)
			if html.contains("src=\"data:image/png;base64,AQID\"")));
	}

	#[test]
	fn mailParserRejectsExecutableCidMimeAndRelativeImages()
	{
		let parts = vec![Attachment {
			filename: None,
			content_type: "image/svg+xml".to_string(),
			content_id: Some("vector".to_string()),
			data: b"<svg onload='alert(1)'></svg>".to_vec(),
		}];

		let sanitized = ImapMailParser::html_sanitize(
			"<img src=\"cid:vector\"><img src=\"/local/session/path\">",
			&parts,
		).unwrap();

		assert!(!sanitized.contains("image/svg"));
		assert!(!sanitized.contains("cid:"));
		assert!(!sanitized.contains("/local/session/path"));
	}

	#[test]
	fn mailParserRejectsOversizedAttachmentMetadata()
	{
		let raw = format!(
			"Content-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"{}\"\r\n\r\ndata",
			"x".repeat(ImapLimits::ATTACHMENT_FILENAME_MAXIMUM_BYTES + 1),
		);
		let parsed = parse_mail(raw.as_bytes()).unwrap();
		let mut mail = ImapMail::default();

		assert_eq!(ImapMailParser::attachment_apply(&mut mail,&parsed).unwrap_err(),ImapError::RESOURCE_LIMIT);
	}

	#[test]
	fn mailParserRejectsOversizedAttachmentPayloadWithoutAllocatingIt()
	{
		assert!(ImapMailParser::attachmentSize_require(0,ImapLimits::ATTACHMENT_INDIVIDUAL_MAXIMUM_BYTES).is_ok());
		assert_eq!(
			ImapMailParser::attachmentSize_require(0,ImapLimits::ATTACHMENT_INDIVIDUAL_MAXIMUM_BYTES + 1).unwrap_err(),
			ImapError::RESOURCE_LIMIT,
		);
		assert_eq!(
			ImapMailParser::attachmentSize_require(ImapLimits::ATTACHMENT_TOTAL_MAXIMUM_BYTES,1).unwrap_err(),
			ImapError::RESOURCE_LIMIT,
		);
	}

	#[test]
	fn proxyConstructor_rejectsOversizedCredentials()
	{
		let mut config = imap_connector::default();
		config.password = "x".repeat(ImapLimits::CREDENTIAL_MAXIMUM_BYTES + 1);
		let destination = ValidatedImapDestination::test_get(
			"imap.example.com".to_string(),
			vec!["8.8.8.8:993".parse().unwrap()],
		);
		assert!(matches!(ImapProxy::new(config, destination), Err(ImapError::RESOURCE_LIMIT)));
	}

	#[test]
	fn proxyRecognizesGmailInboxCaseInsensitively()
	{
		assert!(ImapProxy::mailbox_isAutomaticallyExcluded("INBOX",true));
		assert!(ImapProxy::mailbox_isAutomaticallyExcluded("Inbox",true));
		assert!(!ImapProxy::mailbox_isAutomaticallyExcluded("INBOX",false));
		assert!(!ImapProxy::mailbox_isAutomaticallyExcluded("Alerts",true));
	}

	#[test]
	fn syncSkipsConnectionForExplicitEmptySelection()
	{
		let mut config = imap_connector::default();
		config.extra = Some(crate::api::proxys::imap_components::imap_connector_extra {
			boxAllowList: Some(Vec::new()),
			..Default::default()
		});
		let destination = ValidatedImapDestination::test_get(
			"imap.example.com".to_string(),
			vec!["8.8.8.8:993".parse().unwrap()],
		);
		let proxy = ImapProxy::new(config,destination).unwrap();

		assert!(proxy.sync_get(ImapSyncRequest::default()).unwrap().is_empty());
	}

	#[test]
	fn proxyConstructor_rejectsTooManySelectedMailboxes()
	{
		let mut config = imap_connector::default();
		config.extra = Some(crate::api::proxys::imap_components::imap_connector_extra {
			boxAllowList: Some((0..=ImapLimits::MAILBOX_MAXIMUM).map(|index| format!("Box{}",index)).collect()),
			..Default::default()
		});
		let destination = ValidatedImapDestination::test_get(
			"imap.example.com".to_string(),
			vec!["8.8.8.8:993".parse().unwrap()],
		);

		assert!(matches!(ImapProxy::new(config,destination),Err(ImapError::RESOURCE_LIMIT)));
	}
}
