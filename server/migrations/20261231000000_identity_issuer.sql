-- A linked identity belongs to the issuer that proved it. Until now it was
-- keyed by the provider's slug and subject alone, so changing a provider's
-- issuer (or deleting a provider and creating another one under its slug)
-- let existing links point at whoever has the same subject at the new issuer.
--
-- `issuer` is the provider's `issuer_url`, or for a provider with manual
-- addresses its `authorization_url`. An identity signs in only while it
-- equals the provider's current value. Existing links get the value of their
-- provider as it is configured now. A link whose provider is gone keeps NULL:
-- the next sign-in with its slug and subject still matches it, once, and
-- records the issuer.
ALTER TABLE user_identities ADD COLUMN issuer TEXT;

UPDATE user_identities i
   SET issuer = COALESCE(NULLIF(p.issuer_url, ''), p.authorization_url)
  FROM oidc_providers p
 WHERE p.slug = i.provider_slug;

-- The same subject at two issuers is two people. NULL counts as one value,
-- so there is still at most one link without an issuer per subject.
ALTER TABLE user_identities DROP CONSTRAINT user_identities_provider_subject_unique;
ALTER TABLE user_identities
    ADD CONSTRAINT user_identities_provider_subject_issuer_unique
    UNIQUE NULLS NOT DISTINCT (provider_slug, subject, issuer);
