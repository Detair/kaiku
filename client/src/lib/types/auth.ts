/**
 * Authentication DTOs: login/register requests and token responses.
 */

export interface LoginRequest {
  server_url: string;
  username: string;
  password: string;
}

export interface RegisterRequest {
  server_url: string;
  username: string;
  email?: string;
  password: string;
  display_name?: string;
}

export interface TokenResponse {
  access_token: string;
  refresh_token: string;
  expires_in: number;
  token_type: string;
}

// OIDC / SSO Types

/** Public OIDC provider info returned from server settings. */
export interface OidcProvider {
  slug: string;
  display_name: string;
  icon_hint: string | null;
}

/** Which auth methods are enabled on the server. */
export interface AuthMethodsConfig {
  local: boolean;
  oidc: boolean;
}

/** Server settings response (public, unauthenticated). */
/** Optional features the server has turned on (contract C22). */
export interface ServerFeatures {
  forum_channels: boolean;
  announcement_channels: boolean;
  scheduled_events: boolean;
  membership_screening: boolean;
}

export interface ServerSettings {
  require_e2ee_setup: boolean;
  oidc_enabled: boolean;
  oidc_providers: OidcProvider[];
  auth_methods: AuthMethodsConfig;
  registration_policy: string;
  /** True while the server has no account: the first registration needs the
   *  one-time setup code, whatever the policy. Absent on older servers: false. */
  setup_code_required?: boolean;
  /** Absent on older servers: treat every feature as on. */
  features?: ServerFeatures;
  /** Public server browser on (ENABLE_GUILD_DISCOVERY). Absent on older servers: on. */
  guild_discovery?: boolean;
  /** Lowest client version the server wants per platform; absent on older servers. */
  min_client_version?: { web?: string | null; desktop?: string | null; android?: string | null } | null;
}

/** Admin auth settings response. */
export interface AuthSettingsResponse {
  auth_methods: AuthMethodsConfig;
  registration_policy: string;
}

/** Admin OIDC provider (full detail, secrets masked). */
export interface AdminOidcProvider {
  id: string;
  slug: string;
  display_name: string;
  icon_hint: string | null;
  provider_type: string;
  issuer_url: string | null;
  authorization_url: string | null;
  token_url: string | null;
  userinfo_url: string | null;
  client_id: string;
  scopes: string;
  enabled: boolean;
  position: number;
  created_at: string;
}

