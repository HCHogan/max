# Media

Pictures, stickers, videos, voice messages and files: how they are
stored, described, shown to the model, sent and read back. The Haskell
version's lessons are noted with the commits that taught them.

## Storing

- **Nodes and handles**: inbound, a QQ attachment's download URL is written
  into its node, `Media { media: Some(Remote(url)) }`, and so is that of a
  picture, video or file in a merged forward's transcript (see
  [Inbound](qq.md#inbound)). The ledger is
  append-only, so a download's result is recorded in `message_media`
  (message, index, sha256). The index is the item's position in the
  message, from 0, and the model's handle is `image#<message id>.<index>`,
  likewise `video#`, `audio#` and `file#`. (In the Haskell version
  `[image#id]` once named the message, which could hold 20 items.)
- **The content store**: `<media dir>/objects/<first two of sha256>/<sha256>`,
  read-only, written to a temporary file and renamed; an existing object
  isn't written again. The Haskell version's layout, so its files moved
  across as they were. No GC.
- **Download** (`media/download.rs`): a derived-data worker (see
  [The three roles](../architecture.md#the-three-roles)), fed by ledger
  notifications, 4 at a time, each within the HTTP client's 10-second
  connect and 60-second overall timeouts; an item over `KEPT_FILE_BYTES`
  (64 MiB) keeps only its metadata. A failure that may not happen again (a
  broken connection, a server error, 429) is retried after 1, 4, 60 and 300
  seconds: the first two within the 10 seconds a model call waits for a
  new picture, the rest to outlast a way out that is down for a while, a
  picture got then being in the next model call. Then a log line, with the
  error's causes, and no failure table. Its scans look back only an hour, since QQ
  URLs expire (the Haskell version retried hundreds of dead links on every
  restart, 9f27fa7). Everything is downloaded, files included, for
  [Reading files](#reading-files). What its first 16 bytes show to be a
  picture (PNG, JPEG, GIF, WebP) is read whole, to get its dimensions and
  make the model's version; anything else is hashed and written to a
  temporary file as it arrives, so a video of tens of MiB is never held in
  memory.
- **Only public addresses are downloaded from** (`media/fetch.rs`). A URL
  in a message is a member's to choose: a card's `preview` is taken as it
  comes, and an attachment's line in a forward's transcript is read out
  of text (see [Inbound](qq.md#inbound)). What is downloaded can be taken into the
  VM with `file`, so without the check a member would have the host fetch
  what a VM is kept off (see [The host](vm.md#the-host)): the host's own
  ports, its LAN and its tailnet. Refused are loopback, private
  (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`),
  link-local, carrier-grade NAT (`100.64.0.0/10`, the tailnet),
  unspecified, broadcast and multicast addresses, and an IPv6 address
  holding one of those as IPv4. `198.18.0.0/15` is not: a transparent
  proxy's fake-IP DNS answers in it. Every address a download connects to
  is checked, a redirect's too: the client's resolver keeps only the
  public addresses of what a name resolves to, and an address written in a
  URL, which is never resolved, is checked before the request and at each
  redirect. A refusal is logged with the address and not retried. Behind
  a proxy named in the environment, which resolves names itself, only the
  addresses written in URLs are checked.
- **The model's version** is made once, at download, and its sha256
  recorded in `media`: a picture over 1568 pixels on its long edge or over
  1 MiB becomes a JPEG 1568 on its long edge, a GIF its first frame, and
  others stay as they are (`media/prepare.rs`). Each is decoded whole
  first, those that stay as they are too: a cut-off file has a whole
  header, and a provider refuses the whole request over it. One that
  doesn't decode has no model's version, so it is left out of requests
  and not captioned. The Haskell version first sent multi-MB originals as
  base64 (0a2addb).

## Captions

`[llm] caption` picks the model, which must see pictures; without one,
nothing is captioned. Captions are in `media_captions`, since `media` is the
download worker's (`media/caption.rs`).

- The download worker hands over each picture it stored with a model's
  version; the startup scan fills in pictures first seen in the last 14 days
  without a caption. One caption per sha256, so a sticker sent again isn't
  captioned again (975eb59).
- 2 minutes a call, 2 at a time, usage recorded as `caption`. A caption is
  one or two sentences in Chinese; for a screenshot it says what it shows
  and quotes the key text; at most 300 characters are stored. After a
  second failure an empty caption is written and the picture isn't tried
  again.
- Stickers get their own prompt: what the sticker is and when it fits, such
  as "翻白眼的猫，表示无语". Anything that doesn't look like a sticker (a
  private photo, a screenshot) is judged SKIP and stays out of the sticker
  library. Each sha256 is captioned once, with the prompt of the kind it
  was first seen as.
- Videos and files get no caption; voice messages use Tencent's
  transcription.

## What the model sees

- **The tail is text**: `[image#123.0: caption]`, or `[image#123.0]` before
  the caption arrives. Pictures in the history aren't sent as pictures,
  since they compete for attention (0ec5752). A caption arriving changes
  its line, and that one cache miss is accepted (see
  [Rules for a stable prefix](context.md#rules-for-a-stable-prefix)).
- **Attached pictures**: pictures and stickers in the first inputs and in
  the messages they quote go into the volatile block as real images, those
  in follow-up input into its `[新消息]` block. Each follows its message's
  line, after its handle; one whose line isn't found goes at the end of the
  block. A picture a trigger quotes is attached even when its message is in
  the tail, at the end of the volatile block; likewise a row fed to a
  running core that quotes a message from before the core started brings
  that message's pictures after its block (so "这是什么" about a picture
  from a few minutes ago sees the picture, not only its caption). Every
  picture seen in a turn is kept, with no cap: the request grows only at
  the end, so its front keeps hitting the cache, and the next turn's tail
  has them as captions. Each is estimated at 1,200 tokens until the
  provider's usage says otherwise.
- **Every model Max uses must see pictures**: there is no text-only
  fallback. Intent reads only text and isn't affected.
- **In the request**, entries store references (principle 7): a `User`
  entry's `images` names which item of which message, not a sha256, since a
  message is shown as soon as it is entered, usually before its picture has
  downloaded. Before each model call `max` looks up `message_media` and
  `media` for the model's version, reads it from the content store and
  hands it through `max-llm` to avouch, which encodes it as base64 straight
  into the request body, keeping no other copy: `input_image` for Responses,
  `image_url` for Chat, each after a text part with its handle. A picture
  entered less than 10 seconds ago and still downloading is waited for,
  within the model call's task; older ones, and those that can't be
  downloaded or read, are left out with a warning, their handle staying in
  the text. QQ's URLs are never passed on: they expire, and the provider may
  not reach them.
- To look at a picture from the records, a program copies it out with
  `tools.file` and shows it with `tools.show`; see
  [Multimodal results](tools.md#multimodal-results).

## Sending images

Every picture Max sends takes the outbound path (see
[Outbound](ledger.md#outbound)): entered as a message of Max's whose node is
media in the content store (`Blob(sha256)`), with its `message_media`, then
handed to the sender. So Max's pictures have handles on the timeline too,
and can be quoted and sent again like anyone's. How QQ uploads and sends
them is in [The official QQ bot](qq.md#outbound).

- **Handles in replies**: a `[sticker#123.0]` or `[image#123.0]` the model
  writes sends that picture. This is how stickers are mostly sent: a sticker
  is part of what is said, its place has to line up with the text, and it
  saves a tool call. The segmenter cuts the handle into a message of its
  own, the text before and after becoming messages of their own in order,
  and drops a `: description` copied from the display form. Entering it,
  the actor looks the handle up in `message_media`, as it checks
  `[reply#id]` (see [Resolution and sending](identity.md#resolution-and-sending)):
  this conversation's pictures and stickers can all be sent, other
  conversations' stickers only, since pictures don't leave their
  conversation; the kind is the node's in that message. A handle not found,
  not downloaded or not allowed is dropped, with a warning.
- **`send_image({ path, caption?, spoiler? })`** sends a picture made or
  fetched in the VM: a chart, a screenshot, a download. It is read on the
  host from the group's `/work` without following symlinks (see
  [Reading files](#reading-files)), PNG, JPEG, GIF or WebP by their header,
  kept as it is (a platform that doesn't take one converts it as it sends
  it), at most 10 MiB (`PICTURE_BYTES`); the caption is at most 4000
  characters, as what a program says is. It is stored, written
  to `media`, entered with a `Post`, and once the sender reports back, its
  handle is returned. `caption` is text under the picture, in the same
  message; `spoiler: true` hides it behind a spoiler mask where supported
  (Discord).
- **`find_stickers({ query, limit? })`** searches the sticker library by
  keywords and sends nothing: `{ stickers: { handle, description }[] }`,
  `limit` 1 to 10, 5 by default; the model picks one and writes its handle.
  The library is every sticker seen in any conversation (node kind sticker),
  by sha256, its handle the latest message where it appeared as a sticker.
  Stickers captioned SKIP or empty are left out, as are those captioned with
  the picture prompt (first seen as a picture).
  - `query` is keywords as `history` takes them (see
    [Recall](context.md#recall)): at most 8, each a substring of the
    lowercased caption. The guide asks for a few short ones that say the
    same thing in different words (`无语 无奈 翻白眼`), since a caption
    names the feeling, what is in the picture and the words on it.
  - Stickers with more of the keywords come first, then those seen last.
    The captions' trigram index serves it, as it does `history`.
- **The sender** uploads for a `file_info` (base64 up to 5 MiB, in parts
  past it) and sends `msg_type = 7`; only `send_image` carries `content`.
  `file_info` is cached in memory by (endpoint, sha256, file name) until an
  hour before it expires, so a sticker sent again within a day isn't
  uploaded again; a restart loses the cache. `qqbot` reads the file from the
  content store as it uploads: digests a MiB at a time, then each part as it
  is put, so a file of hundreds of MiB is never held whole. A chat has one
  queue, so what Max says after a big file waits for it; other groups don't.
  A failed upload is a failed delivery. Each picture counts as one proactive
  message against the group's quota.

## Sending files

- **`send_file({ path, name?, spoiler? })`** sends a file from the VM: a
  document, a spreadsheet, a PDF, an archive. Read like `send_image`'s, from `/work`
  without following symlinks; empty files aren't sent; at most
  `SENT_FILE_BYTES` (200 MiB), copied into the content store a MiB at a time.
  An upload of that size takes a minute or two, longer than a call's 60
  seconds, so the tool doesn't wait for QQ: the file is entered with a
  `Post` of `Act::Queue` as a message of Max's whose node is named file media
  (`DraftNode::File`), `file#id.0` is returned as soon as it is entered, and
  the sender uploads it in its turn; if it doesn't go out, the records mark
  it `（没发出去）` like any message. `name` is the name shown in the group,
  the path's by default, trimmed, without `/`, `\` or control characters, at
  most 100 characters.
- The sender uploads it by name as `file_type = 4`, with no `content`.
- A file in the records can't be sent again by writing its handle, since
  the segmenter knows only picture and sticker handles: Max copies it into
  `/work` with `file` and sends it with `send_file`.
- Files go to private chats too.

## Sending voice messages

- **`send_voice({ path })`** sends an audio file from the VM as a voice
  message, which the chat shows as a bar that plays. Read and queued as
  `send_file`'s is: from `/work` without following symlinks, not empty, at
  most `SENT_VOICE_BYTES` (16 MiB; QQ's documentation has one past 20 MB go
  as a file), entered with a `Post` of `Act::Queue` as a message of Max's
  whose node is audio media (`DraftNode::Voice`), and `audio#id.0` returned
  as soon as it is entered.
- The sender uploads it as `file_type = 3`, with no `content` and no name.
  QQ converts what it is given and knows it by its content: MP3, WAV and Ogg
  are taken (see [QQ](qq.md)), and what isn't audio is refused at the
  upload, so the row is marked `（没发出去）`.
- **The audio is Max's to make**, in its VM: the host speaks no text and
  converts nothing. The guide names the formats, and ffmpeg for the rest.
- **The records keep the audio and nothing of what it says**: Max's own
  voice message reads `[audio#id.0]`, where one that came in carries
  Tencent's transcript. The guide says so.

## Reading files

Programs copy media from the records into `/work` on demand; nothing of
the content store is mounted in the VM (a writable hard-linked view would
let the guest, root on virtiofs as `maxx`, chmod and rewrite the store's own
inodes).

- **`file({ handle })`** (`service/chat_file.rs`; `tools.file` in a
  program, `maxx file` in a command): the host looks up the handle in
  `message_media`. It takes `file#123.0`, the display form
  `[file#123.0: name]`, and handles of pictures, stickers, videos and voice
  messages. Only this conversation's media that has been downloaded (up to
  64 MiB) is accepted; it is copied to `/work/chat/` and
  `{ path, name, size }` returned.
  - A file with a name is `<message id>.<index>-<name>`, the name (chosen by
    a group member) with `/`, `\` and control characters replaced by `_` and
    cut to 150 bytes.
  - Others are `<message id>.<index>.<extension>`, the extension from the
    MIME type (`image/jpeg` gives `jpg`, short subtypes are used as they
    are, otherwise none).
- **All host access to `/work` goes through one place**, `max::service::work`:
  it reads, writes and makes directories one path component at a time,
  following a link at no component, so a link the guest places can't send
  the host outside `/work`. It writes a temporary file and renames it into
  place; a `chat` that is a link, or a target that is a directory, is
  `bad_path`; a link at the target is itself replaced. The full output of
  `run_code` and `shell` (`.max/out`) and the memory file go
  through it too, and full output is written only to new files: if anything
  already has that name, a link included, nothing is written.
- No cleanup: `/work/chat` holds ordinary files, which programs delete
  themselves.
