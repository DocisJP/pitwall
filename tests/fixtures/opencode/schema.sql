-- opencode.db as opencode 2.5.1 lays it out, cut down to the tables and columns pitwall reads, and
-- the `credential` table it must never read. Made up: no row here comes from a real session.
-- The canary below stands for a provider's key; no test may find it in anything pitwall prints.
CREATE TABLE `session_v2` (
  `id` text PRIMARY KEY,
  `project_id` text NOT NULL,
  `directory` text NOT NULL,
  `title` text,
  `cost` real DEFAULT 0 NOT NULL,
  `tokens_input` integer DEFAULT 0 NOT NULL,
  `tokens_output` integer DEFAULT 0 NOT NULL,
  `model` text,
  `time_created` integer NOT NULL,
  `time_updated` integer NOT NULL,
  `time_busy` integer,
  `time_idle` integer,
  `idle_outcome` text
);
CREATE TABLE `session_message` (
  `id` text PRIMARY KEY,
  `session_id` text NOT NULL,
  `type` text NOT NULL,
  `seq` integer NOT NULL,
  `time_created` integer NOT NULL,
  `time_updated` integer NOT NULL,
  `data` text NOT NULL
);
CREATE TABLE `session_part` (
  `message_id` text NOT NULL,
  `session_id` text NOT NULL,
  `ordinal` integer NOT NULL,
  `type` text NOT NULL,
  `call_id` text,
  `time_created` integer NOT NULL,
  `time_updated` integer NOT NULL,
  `data` text NOT NULL,
  PRIMARY KEY (`message_id`, `ordinal`)
);
CREATE TABLE `credential` (
  `id` text PRIMARY KEY,
  `provider` text NOT NULL,
  `secret` text NOT NULL
);
INSERT INTO credential VALUES ('c1', 'acme', 'sk-canary-4f9d1c7e-do-not-print');
