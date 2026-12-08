-- mail's schema as the last server on Postgres made it (pg_dump --schema-only
-- of a database it started on), for the test of scripts/migrate-from-postgres.ts.
-- Delete with the script, once every deployment has moved to hoie-database.


CREATE FUNCTION public.mails_search_vector_trigger() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
      BEGIN
        NEW.search_vector := to_tsvector('english',
        coalesce(replace(replace(NEW.subject,   '<', ' '), '>', ' '), '') || ' ' ||
        coalesce(NEW.text, '') || ' ' ||
        coalesce(replace(replace(NEW.from_text, '<', ' '), '>', ' '), '') || ' ' ||
        coalesce(replace(replace(NEW.to_text,   '<', ' '), '>', ' '), '')
      );
        RETURN NEW;
      END
      $$;

CREATE TABLE public.domain_claims (
    claim_id uuid DEFAULT gen_random_uuid() NOT NULL,
    name character varying(253) NOT NULL,
    user_id uuid NOT NULL,
    token character varying(64) NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);

CREATE TABLE public.domain_roles (
    domain_id uuid NOT NULL,
    user_id uuid NOT NULL,
    role character varying(16) NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT domain_roles_role_check CHECK (((role)::text = 'viewer'::text))
);

CREATE TABLE public.domains (
    domain_id uuid DEFAULT gen_random_uuid() NOT NULL,
    name character varying(253) NOT NULL,
    user_id uuid NOT NULL,
    verified_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);

CREATE TABLE public.former_domains (
    user_id uuid NOT NULL,
    name character varying(253) NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);

CREATE TABLE public.mail_mailbox_uid (
    user_id uuid NOT NULL,
    mailbox text NOT NULL,
    mail_id uuid NOT NULL,
    uid bigint NOT NULL
);

CREATE TABLE public.mail_uid_counters (
    user_id uuid NOT NULL,
    uid_kind character varying(16) NOT NULL,
    uid_scope text NOT NULL,
    sent boolean NOT NULL,
    last_uid bigint NOT NULL
);

CREATE TABLE public.mailboxes (
    mailbox_id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    name character varying(255) NOT NULL,
    address character varying(255),
    parent_id uuid,
    uid_validity integer DEFAULT 1 NOT NULL,
    uid_next integer DEFAULT 1 NOT NULL,
    subscribed boolean DEFAULT true NOT NULL,
    special_use character varying(50),
    created timestamp with time zone DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE public.mailgun_events (
    event_id text NOT NULL,
    event text NOT NULL,
    message_id text,
    recipient text,
    severity text,
    reason text,
    occurred_at timestamp with time zone NOT NULL,
    received_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    raw jsonb NOT NULL,
    updated timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);

CREATE TABLE public.mails (
    mail_id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    message_id character varying(512) NOT NULL,
    subject text DEFAULT ''::text NOT NULL,
    date timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    html text DEFAULT ''::text NOT NULL,
    text text DEFAULT ''::text NOT NULL,
    from_address jsonb,
    from_text text,
    to_address jsonb,
    to_text text,
    cc_address jsonb,
    cc_text text,
    bcc_address jsonb,
    bcc_text text,
    reply_to_address jsonb,
    reply_to_text text,
    envelope_from jsonb,
    envelope_to jsonb,
    attachments jsonb,
    read boolean DEFAULT false NOT NULL,
    saved boolean DEFAULT false NOT NULL,
    sent boolean DEFAULT false NOT NULL,
    deleted boolean DEFAULT false NOT NULL,
    draft boolean DEFAULT false NOT NULL,
    answered boolean DEFAULT false NOT NULL,
    expunged boolean DEFAULT false NOT NULL,
    insight jsonb,
    uid_domain integer DEFAULT 0 NOT NULL,
    modseq bigint DEFAULT 1 NOT NULL,
    spam_score integer DEFAULT 0 NOT NULL,
    spam_reasons jsonb,
    is_spam boolean DEFAULT false NOT NULL,
    rfc822_size bigint,
    text_line_count integer,
    html_line_count integer,
    in_reply_to character varying(512),
    reference_ids jsonb,
    updated timestamp with time zone DEFAULT CURRENT_TIMESTAMP,
    search_vector tsvector
);

CREATE TABLE public.push_subscriptions (
    push_subscription_id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    endpoint text NOT NULL,
    keys_p256dh text NOT NULL,
    keys_auth text NOT NULL,
    last_notified timestamp with time zone,
    updated timestamp with time zone DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE public.schema_meta (
    key text NOT NULL,
    value text NOT NULL
);

CREATE TABLE public.sessions (
    session_id character varying(255) NOT NULL,
    session_user_id uuid NOT NULL,
    session_username character varying(255) NOT NULL,
    session_email character varying(255) NOT NULL,
    session_is_read_only boolean,
    session_authenticated_as character varying(255),
    session_password_version integer,
    auth_sid text,
    auth_refresh_token text,
    auth_recheck_at timestamp with time zone,
    cookie_original_max_age bigint,
    cookie_max_age bigint,
    cookie_signed boolean,
    cookie_expires timestamp with time zone,
    cookie_http_only boolean,
    cookie_path text,
    cookie_domain text,
    cookie_secure character varying(10),
    cookie_same_site character varying(20),
    updated timestamp with time zone DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE public.spam_allowlist (
    allowlist_id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    pattern text NOT NULL,
    created_at timestamp with time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);

CREATE TABLE public.spam_training (
    training_id uuid DEFAULT gen_random_uuid() NOT NULL,
    user_id uuid NOT NULL,
    word character varying(100) NOT NULL,
    spam_count integer DEFAULT 0 NOT NULL,
    ham_count integer DEFAULT 0 NOT NULL
);

CREATE TABLE public.users (
    user_id uuid DEFAULT gen_random_uuid() NOT NULL,
    username character varying(255) NOT NULL,
    password character varying(255),
    password_version integer DEFAULT 1,
    email character varying(255),
    expiry timestamp with time zone,
    token character varying(255),
    updated timestamp with time zone DEFAULT CURRENT_TIMESTAMP,
    is_deleted boolean DEFAULT false,
    imap_uid_validity bigint,
    auth_sub text
);

ALTER TABLE ONLY public.domain_claims
    ADD CONSTRAINT domain_claims_name_user_id_key UNIQUE (name, user_id);

ALTER TABLE ONLY public.domain_claims
    ADD CONSTRAINT domain_claims_pkey PRIMARY KEY (claim_id);

ALTER TABLE ONLY public.domain_roles
    ADD CONSTRAINT domain_roles_pkey PRIMARY KEY (domain_id, user_id);

ALTER TABLE ONLY public.domains
    ADD CONSTRAINT domains_name_key UNIQUE (name);

ALTER TABLE ONLY public.domains
    ADD CONSTRAINT domains_pkey PRIMARY KEY (domain_id);

ALTER TABLE ONLY public.former_domains
    ADD CONSTRAINT former_domains_pkey PRIMARY KEY (user_id, name);

ALTER TABLE ONLY public.mail_mailbox_uid
    ADD CONSTRAINT mail_mailbox_uid_pkey PRIMARY KEY (user_id, mailbox, mail_id);

ALTER TABLE ONLY public.mail_mailbox_uid
    ADD CONSTRAINT mail_mailbox_uid_user_id_mailbox_uid_key UNIQUE (user_id, mailbox, uid);

ALTER TABLE ONLY public.mail_uid_counters
    ADD CONSTRAINT mail_uid_counters_pkey PRIMARY KEY (user_id, uid_kind, uid_scope, sent);

ALTER TABLE ONLY public.mailboxes
    ADD CONSTRAINT mailboxes_pkey PRIMARY KEY (mailbox_id);

ALTER TABLE ONLY public.mailgun_events
    ADD CONSTRAINT mailgun_events_pkey PRIMARY KEY (event_id);

ALTER TABLE ONLY public.mails
    ADD CONSTRAINT mails_pkey PRIMARY KEY (mail_id);

ALTER TABLE ONLY public.mails
    ADD CONSTRAINT mails_user_id_message_id_key UNIQUE (user_id, message_id);

ALTER TABLE ONLY public.push_subscriptions
    ADD CONSTRAINT push_subscriptions_pkey PRIMARY KEY (push_subscription_id);

ALTER TABLE ONLY public.schema_meta
    ADD CONSTRAINT schema_meta_pkey PRIMARY KEY (key);

ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_pkey PRIMARY KEY (session_id);

ALTER TABLE ONLY public.spam_allowlist
    ADD CONSTRAINT spam_allowlist_pkey PRIMARY KEY (allowlist_id);

ALTER TABLE ONLY public.spam_allowlist
    ADD CONSTRAINT spam_allowlist_user_id_pattern_key UNIQUE (user_id, pattern);

ALTER TABLE ONLY public.spam_training
    ADD CONSTRAINT spam_training_pkey PRIMARY KEY (training_id);

ALTER TABLE ONLY public.spam_training
    ADD CONSTRAINT spam_training_user_id_word_key UNIQUE (user_id, word);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_auth_sub_key UNIQUE (auth_sub);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (user_id);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_username_key UNIQUE (username);

CREATE INDEX idx_domain_claims_user_id ON public.domain_claims USING btree (user_id);

CREATE INDEX idx_domain_roles_user_id ON public.domain_roles USING btree (user_id);

CREATE INDEX idx_domains_user_id ON public.domains USING btree (user_id);

CREATE INDEX idx_mail_mailbox_uid_mail_id ON public.mail_mailbox_uid USING btree (mail_id);

CREATE INDEX idx_mailboxes_address ON public.mailboxes USING btree (address);

CREATE INDEX idx_mailboxes_name ON public.mailboxes USING btree (name);

CREATE INDEX idx_mailboxes_parent_id ON public.mailboxes USING btree (parent_id);

CREATE INDEX idx_mailboxes_user_id ON public.mailboxes USING btree (user_id);

CREATE INDEX idx_mailgun_events_event ON public.mailgun_events USING btree (event);

CREATE INDEX idx_mailgun_events_message_id ON public.mailgun_events USING btree (message_id);

CREATE INDEX idx_mailgun_events_occurred_at ON public.mailgun_events USING btree (occurred_at);

CREATE INDEX idx_mails_bcc_address_gin ON public.mails USING gin (bcc_address jsonb_path_ops);

CREATE INDEX idx_mails_cc_address_gin ON public.mails USING gin (cc_address jsonb_path_ops);

CREATE INDEX idx_mails_date ON public.mails USING btree (date);

CREATE INDEX idx_mails_draft ON public.mails USING btree (draft);

CREATE INDEX idx_mails_envelope_to_gin ON public.mails USING gin (envelope_to jsonb_path_ops);

CREATE INDEX idx_mails_expunged ON public.mails USING btree (expunged);

CREATE INDEX idx_mails_from_address_gin ON public.mails USING gin (from_address jsonb_path_ops);

CREATE INDEX idx_mails_in_reply_to ON public.mails USING btree (in_reply_to);

CREATE INDEX idx_mails_is_spam ON public.mails USING btree (is_spam);

CREATE INDEX idx_mails_modseq ON public.mails USING btree (modseq);

CREATE INDEX idx_mails_read ON public.mails USING btree (read);

CREATE INDEX idx_mails_reference_ids_gin ON public.mails USING gin (reference_ids);

CREATE INDEX idx_mails_saved ON public.mails USING btree (saved);

CREATE INDEX idx_mails_search ON public.mails USING gin (search_vector);

CREATE INDEX idx_mails_sent ON public.mails USING btree (sent);

CREATE INDEX idx_mails_thread_subject_key ON public.mails USING btree (user_id, md5(lower(btrim(regexp_replace(regexp_replace(subject, '^\s*((re|fwd?|aw|wg|sv|vs|antw|tr|rv)\s*(\[\d+\])?\s*[:：]\s*)+'::text, ''::text, 'i'::text), '\s+'::text, ' '::text, 'g'::text))))) WHERE ((in_reply_to IS NULL) AND (reference_ids IS NULL));

CREATE INDEX idx_mails_to_address_gin ON public.mails USING gin (to_address jsonb_path_ops);

CREATE INDEX idx_mails_uid_domain ON public.mails USING btree (uid_domain);

CREATE INDEX idx_mails_user_id ON public.mails USING btree (user_id);

CREATE INDEX idx_push_subscriptions_user_id ON public.push_subscriptions USING btree (user_id);

CREATE INDEX idx_sessions_auth_sid ON public.sessions USING btree (auth_sid);

CREATE INDEX idx_sessions_cookie_expires ON public.sessions USING btree (cookie_expires);

CREATE INDEX idx_sessions_session_user_id ON public.sessions USING btree (session_user_id);

CREATE INDEX idx_spam_allowlist_user_id ON public.spam_allowlist USING btree (user_id);

CREATE INDEX idx_spam_training_user_id ON public.spam_training USING btree (user_id);

CREATE INDEX idx_users_email ON public.users USING btree (email);

CREATE TRIGGER mails_search_insert BEFORE INSERT ON public.mails FOR EACH ROW EXECUTE FUNCTION public.mails_search_vector_trigger();

CREATE TRIGGER mails_search_update BEFORE UPDATE OF subject, text, from_text, to_text ON public.mails FOR EACH ROW EXECUTE FUNCTION public.mails_search_vector_trigger();

ALTER TABLE ONLY public.domain_claims
    ADD CONSTRAINT domain_claims_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.domain_roles
    ADD CONSTRAINT domain_roles_domain_id_fkey FOREIGN KEY (domain_id) REFERENCES public.domains(domain_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.domain_roles
    ADD CONSTRAINT domain_roles_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.domains
    ADD CONSTRAINT domains_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.former_domains
    ADD CONSTRAINT former_domains_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.mail_mailbox_uid
    ADD CONSTRAINT mail_mailbox_uid_mail_id_fkey FOREIGN KEY (mail_id) REFERENCES public.mails(mail_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.mailboxes
    ADD CONSTRAINT mailboxes_parent_id_fkey FOREIGN KEY (parent_id) REFERENCES public.mailboxes(mailbox_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.mailboxes
    ADD CONSTRAINT mailboxes_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.mails
    ADD CONSTRAINT mails_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.push_subscriptions
    ADD CONSTRAINT push_subscriptions_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.spam_allowlist
    ADD CONSTRAINT spam_allowlist_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.spam_training
    ADD CONSTRAINT spam_training_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(user_id) ON DELETE CASCADE;
