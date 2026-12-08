/* Generated from aex-server schemas. */
import type {
  Call,
  Checkpoint,
  Command,
  Content,
  CreateSession,
  CredentialInput,
  ErrorDetail,
  ErrorResponse,
  Event,
  EventList,
  ExecutorCredential,
  ExecutorRegistration,
  Input,
  Media,
  ModelCredential,
  ModelRequest,
  ModelUsage,
  Reply,
  Restore,
  Result,
  Session,
  SessionConfig,
  SessionList,
  Status,
  SyncStatus,
  Tool,
  ToolBinding,
  ToolCatalog,
  ToolResult,
  ToolScope
} from "@aexhq/brain";

/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "GrantSession".
 */
export type GrantSession = string | CreateSession;
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "AttachmentMedia".
 */
export type AttachmentMedia = Media | PdfMedia;
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "FileMediaType".
 */
export type FileMediaType = "application/pdf";
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "PdfType".
 */
export type PdfType = "file";
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Billing".
 */
export type Billing = "preview_customer_model_keys" | "prepaid_customer_model_keys";
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "BillingMode".
 */
export type BillingMode = "preview" | "prepaid";
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Mode".
 */
export type Mode = "test" | "live";
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "SyncPayment".
 */
export type SyncPayment =
  | {
      checkout_id?: string | null;
      id: string;
      kind: "topup";
    }
  | {
      id: string;
      kind: "refund";
      refund_id?: string | null;
    };

export interface AexContracts {}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "ClientAccess".
 */
export interface ClientAccess {
  expires_at: number;
  id: string;
  session: CreateSession;
  token: string;
  tools: Tool[];
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "ClientGrantInput".
 */
export interface ClientGrantInput {
  expires_at: number;
  origin: string;
  session: GrantSession;
  tools?: Tool[];
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Composition".
 */
export interface Composition {
  create: CreateSession;
  session?: string | null;
  tools: Tool[];
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "ProviderCatalog".
 */
export interface ProviderCatalog {
  operations: string[];
  profiles: {
    [k: string]: number;
  };
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Catalog".
 */
export interface Catalog {
  providers: {
    [k: string]: ProviderCatalog;
  };
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "UploadGrantInput".
 */
export interface UploadGrantInput {
  bytes: number;
  content_type: string;
  expires_at?: number | null;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "UploadGrant".
 */
export interface UploadGrant {
  attachment_expires_at: number;
  bytes: number;
  content_type: string;
  expires_at: number;
  id: string;
  token: string;
  upload_url: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "AttachmentLimits".
 */
export interface AttachmentLimits {
  bytes_per_account: number;
  count_per_account: number;
  max_bytes: number;
  region: string;
  session_retention_secs: number;
  ttl_secs: number;
  upload_grant_secs: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "PdfMedia".
 */
export interface PdfMedia {
  media_type: FileMediaType;
  type: PdfType;
  url: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Attachment".
 */
export interface Attachment {
  expires_at: number;
  id: string;
  media: AttachmentMedia;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Limits".
 */
export interface Limits {
  accounts: number;
  active_turns_per_account: number;
  claims_per_account: number;
  executors_per_account: number;
  keys_per_account: number;
  minimum_free_disk_bytes: number;
  request_bytes: number;
  requests: number;
  requests_per_account: number;
  response_bytes: number;
  retained_bytes_per_account: number;
  retention_secs: number;
  sessions_per_account: number;
  streams_per_account: number;
  turn_reserve_bytes: number;
  upstream_timeout_secs: number;
  usage_max_age_secs: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "TokenUsage".
 */
export interface TokenUsage {
  charged_micro_usd: number;
  pending_estimate_micro_usd: number;
  rated_micro_usd: number;
  reported_input_tokens: number;
  reported_output_tokens: number;
  unmeasured_calls: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Usage".
 */
export interface Usage {
  active_turns: number;
  attachment_bytes: number;
  attachments: number;
  measured_at?: number | null;
  model: TokenUsage;
  retained_bytes: number;
  sessions: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Account".
 */
export interface Account {
  billing: Billing;
  created: number;
  email?: string | null;
  id: string;
  limits: Limits;
  usage: Usage;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "TokenEvidence".
 */
export interface TokenEvidence {
  pending_estimate_micro_usd: number;
  reported_input_tokens: number;
  reported_output_tokens: number;
  unmeasured_calls: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "ApiKey".
 */
export interface ApiKey {
  active: boolean;
  created: number;
  id: string;
  name: string;
  prefix: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "IssuedKey".
 */
export interface IssuedKey {
  key: ApiKey;
  token: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "KeyInput".
 */
export interface KeyInput {
  name: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "LoginGrantInput".
 */
export interface LoginGrantInput {
  code_challenge: string;
  redirect_uri: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "LoginGrant".
 */
export interface LoginGrant {
  code: string;
  expires: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "LoginExchange".
 */
export interface LoginExchange {
  code: string;
  code_verifier: string;
  redirect_uri: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "AccountSession".
 */
export interface AccountSession {
  expires: number;
  token: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Pricebook".
 */
export interface Pricebook {
  id: string;
  rates: {
    attachment_byte_secs?: Rate;
    egress_bytes?: Rate;
    model_tokens?: Rate;
    sandbox_ms?: Rate;
    turn_ms?: Rate;
  };
}
/**
 * A rational price in micro-USD. Rating rounds once over cumulative resource usage.
 *
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Rate".
 */
export interface Rate {
  micro_usd: number;
  units: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Wallet".
 */
export interface Wallet {
  accepted_pricebook?: string | null;
  accepted_rates?: Pricebook | null;
  available_micro_usd: number;
  balance_micro_usd: number;
  currency: string;
  mode: BillingMode;
  offered_pricebook?: Pricebook | null;
  payment_mode?: Mode | null;
  pending_estimate_micro_usd: number;
  reserved_micro_usd: number;
  spend_limit_micro_usd?: number | null;
  spent_this_month_micro_usd: number;
  suspended: boolean;
  topup_amounts_cents: number[];
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "BillingSettings".
 */
export interface BillingSettings {
  pricebook: string;
  spend_limit_micro_usd: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "LedgerEntry".
 */
export interface LedgerEntry {
  created: number;
  delta_micro_usd: number;
  description: string;
  id: number;
  kind: string;
  reference: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "LedgerPage".
 */
export interface LedgerPage {
  entries: LedgerEntry[];
  next_before?: number | null;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "TopupInput".
 */
export interface TopupInput {
  amount_cents: number;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Topup".
 */
export interface Topup {
  amount_cents: number;
  checkout_url?: string | null;
  created: number;
  id: string;
  receipt_url?: string | null;
  refunded_cents: number;
  state: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "RefundInput".
 */
export interface RefundInput {
  amount_cents: number;
  topup: string;
}
/**
 * This interface was referenced by `AexContracts`'s JSON-Schema
 * via the `definition` "Refund".
 */
export interface Refund {
  amount_cents: number;
  created: number;
  id: string;
  state: string;
  topup: string;
}
