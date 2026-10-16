export * as PromptInput from "./prompt-input.js"

import { Schema } from "effect"
import { Agent } from "./agent.js"
import { Model } from "./model.js"
import { AgentAttachment, FileSource, PromptMention } from "./prompt.js"
import { optional } from "./schema.js"
import { SessionInbox } from "./session-inbox.js"
import { SessionMessage } from "./session-message.js"
import { Skill } from "./skill.js"

export interface FileAttachment extends Schema.Schema.Type<typeof FileAttachment> {}
export const FileAttachment = Schema.Struct({
  uri: Schema.String.annotate({
    description:
      "A file: URL on the server (a file, a directory, or ?start=N&end=M for lines of a text file), a data: URL, or a media: ref from a message. Up to 20 MB.",
  }),
  // Source metadata does not require reopening the original file.
  source: FileSource.pipe(optional),
  name: Schema.String.pipe(optional),
  description: Schema.String.pipe(optional),
  mention: PromptMention.pipe(optional),
}).annotate({ identifier: "PromptInput.FileAttachment" })

export interface Prompt extends Schema.Schema.Type<typeof Prompt> {}
export interface SkillAttachment extends Schema.Schema.Type<typeof SkillAttachment> {}
export const SkillAttachment = Schema.Struct({
  id: Skill.ID,
  mention: PromptMention.pipe(optional),
}).annotate({ identifier: "PromptInput.SkillAttachment" })

export const Prompt = Schema.Struct({
  text: Schema.String,
  files: Schema.Array(FileAttachment).pipe(optional),
  agents: Schema.Array(AgentAttachment).pipe(optional),
  skills: Schema.Array(SkillAttachment).pipe(optional),
}).annotate({ identifier: "PromptInput" })

export interface Context extends Schema.Schema.Type<typeof Context> {}
export const Context = Schema.Struct({
  id: SessionMessage.ID,
  ...SessionInbox.SyntheticPayload.fields,
}).annotate({ identifier: "PromptInput.Context" })

export interface Selection extends Schema.Schema.Type<typeof Selection> {}
export const Selection = Schema.Struct({
  agent: Agent.ID,
  model: Model.Ref,
}).annotate({ identifier: "PromptInput.Selection" })
