-- A linked identity belongs to the issuer that proved it. Until now it was
-- keyed by the provider's slug and subject alone, so changing a provider's
-- issuer (or deleting a provider and creating another one under its slug)
-- let existing links point at whoever has the same subject at the new issuer.
--
-- `issuer` is the provider's `issuer_url`, or for a provider with manual
-- addresses the three that decide whose identity comes back, joined by one
-- space: `authorization_url token_url userinfo_url` (a missing one is empty).
-- This is `OidcProviderRow::identity_issuer`. An identity signs in only while
-- it equals the provider's current value. Existing links get the value of
-- their provider as it is configured now. A link whose provider is gone keeps
-- NULL: nobody can tell any more who proved it, so it never signs in. It
-- stays listed for its owner, who can unlink it.
ALTER TABLE user_identities ADD COLUMN issuer TEXT;

UPDATE user_identities i
   SET issuer = COALESCE(
           NULLIF(p.issuer_url, ''),
           COALESCE(p.authorization_url, '') || ' ' || COALESCE(p.token_url, '')
               || ' ' || COALESCE(p.userinfo_url, ''))
  FROM oidc_providers p
 WHERE p.slug = i.provider_slug;

-- The same subject at two issuers is two people. Plain UNIQUE, so that NULLs
-- are distinct: a link without an issuer names nobody and must not keep the
-- same subject of a provider created later from being linked.
ALTER TABLE user_identities DROP CONSTRAINT user_identities_provider_subject_unique;
ALTER TABLE user_identities
    ADD CONSTRAINT user_identities_provider_subject_issuer_unique
    UNIQUE (provider_slug, subject, issuer);
