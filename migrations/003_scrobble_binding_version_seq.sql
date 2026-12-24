-- Keep the high-water mark independent of the lifetime of any one binding.
LOCK TABLE public.user_scrobble_accounts IN ACCESS EXCLUSIVE MODE;

CREATE SEQUENCE public.user_scrobble_accounts_binding_version_seq AS bigint
    OWNED BY public.user_scrobble_accounts.binding_version;

SELECT setval(
    'public.user_scrobble_accounts_binding_version_seq',
    GREATEST(COALESCE((SELECT MAX(binding_version) FROM public.user_scrobble_accounts), 0), 1),
    true
);

ALTER TABLE public.user_scrobble_accounts
    ALTER COLUMN binding_version SET DEFAULT nextval('public.user_scrobble_accounts_binding_version_seq');
