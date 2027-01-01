//! Strong beta and GA Managed Skills DTOs over one durable Skill aggregate.

use serde::{Deserialize, Serialize};

/// SDK: inline — `Skill.type` (also `BetaSkill.type`).
#[derive(Debug, Clone, Copy, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum SkillObjectType {
    #[serde(rename = "skill")]
    Skill,
}

/// SDK: inline — `SkillVersion.type` (also `BetaSkillVersion.type`).
#[derive(Debug, Clone, Copy, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum SkillVersionObjectType {
    #[serde(rename = "skill_version")]
    SkillVersion,
}

/// SDK: inline — `DeletedSkill.type`.
#[derive(Debug, Clone, Copy, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum DeletedSkillObjectType {
    #[serde(rename = "skill_deleted")]
    SkillDeleted,
}

/// SDK: inline — `DeletedSkillVersion.type`.
#[derive(Debug, Clone, Copy, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum DeletedSkillVersionObjectType {
    #[serde(rename = "skill_version_deleted")]
    SkillVersionDeleted,
}

/// GA `SkillListParams`.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SkillListParams {
    #[serde(
        default,
        deserialize_with = "super::page::deserialize_optional_query_value"
    )]
    pub page: Option<String>,
    #[serde(default)]
    pub limit: Option<u16>,
    #[serde(
        default,
        deserialize_with = "super::page::deserialize_optional_query_value"
    )]
    pub source: Option<String>,
}

/// Beta `SkillListParams` including the generated `beta=true` selector.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BetaSkillListParams {
    #[serde(
        default,
        deserialize_with = "super::page::deserialize_optional_query_value"
    )]
    pub page: Option<String>,
    #[serde(default)]
    pub limit: Option<u16>,
    #[serde(
        default,
        deserialize_with = "super::page::deserialize_optional_query_value"
    )]
    pub source: Option<String>,
}

/// GA `VersionListParams`; versions accept only the shared cursor fields.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SkillVersionListParams {
    #[serde(
        default,
        deserialize_with = "super::page::deserialize_optional_query_value"
    )]
    pub page: Option<String>,
    #[serde(default)]
    pub limit: Option<u16>,
}

/// Beta `VersionListParams` plus the SDK's generated path selector.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BetaSkillVersionListParams {
    #[serde(
        default,
        deserialize_with = "super::page::deserialize_optional_query_value"
    )]
    pub page: Option<String>,
    #[serde(default)]
    pub limit: Option<u16>,
}

/// GA `SkillSource` object.
#[derive(Debug, Clone, Copy, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SkillSource {
    Custom,
    Anthropic,
    AnthropicExample,
    Plugin,
}

/// GA `Skill`.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Skill {
    pub id: String,
    pub created_at: String,
    pub display_name: String,
    pub latest_version_id: String,
    pub source: SkillSource,
    #[serde(rename = "type")]
    pub kind: SkillObjectType,
    pub updated_at: String,
}

/// Beta `BetaSkill` retained for SDK 0.117 compatibility.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BetaSkill {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: SkillObjectType,
    pub created_at: String,
    pub updated_at: String,
    pub display_title: Option<String>,
    pub latest_version: Option<String>,
    pub source: &'static str,
}

/// GA `SkillVersion`.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SkillVersion {
    pub id: String,
    pub created_at: String,
    pub description: String,
    pub name: String,
    pub skill_id: String,
    #[serde(rename = "type")]
    pub kind: SkillVersionObjectType,
}

/// Beta `BetaSkillVersion` retained for the beta versions API.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BetaSkillVersion {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: SkillVersionObjectType,
    pub created_at: String,
    pub description: String,
    pub directory: String,
    pub name: String,
    pub skill_id: String,
    pub version: String,
}

/// Internal protocol union selected before projection. It is not another
/// resource model: each variant is one official SDK response type.
///
/// SDK: none — crate-private untagged switch between the beta and GA skill responses, chosen by API surface.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum SkillWire {
    Beta(BetaSkill),
    Ga(Skill),
}

/// SDK: none — crate-private untagged switch between the beta and GA skill version responses.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum SkillVersionWire {
    Beta(BetaSkillVersion),
    Ga(SkillVersion),
}

/// `DeletedSkill` (SDK `1.25.0+`, `?beta=true` and GA).
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DeletedSkill {
    pub id: String,
    pub skill_id: String,
    #[serde(rename = "type")]
    pub kind: DeletedSkillObjectType,
}

/// Historical `SkillDeleteResponse` (legacy `anthropic-beta: skills-2025-10-02`, SDK `<=0.121.0`).
///
/// SDK: none — crate-private legacy capability-beta projection without `skill_id`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct LegacyDeletedSkill {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: DeletedSkillObjectType,
}

/// SDK: none — crate-private untagged switch between legacy capability-beta and current deleted skill responses.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum DeletedSkillWire {
    Legacy(LegacyDeletedSkill),
    Current(DeletedSkill),
}

/// `DeletedSkillVersion` (SDK `1.25.0+`, `?beta=true` and GA).
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DeletedSkillVersion {
    pub id: String,
    pub skill_version_id: String,
    #[serde(rename = "type")]
    pub kind: DeletedSkillVersionObjectType,
}

/// Historical `VersionDeleteResponse` (legacy `anthropic-beta: skills-2025-10-02`, SDK `<=0.121.0`).
///
/// SDK: none — crate-private legacy capability-beta projection without `skill_version_id`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct LegacyDeletedSkillVersion {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: DeletedSkillVersionObjectType,
}

/// SDK: none — crate-private untagged switch between legacy capability-beta and current deleted skill version responses.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum DeletedSkillVersionWire {
    Legacy(LegacyDeletedSkillVersion),
    Current(DeletedSkillVersion),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_skill_list_surfaces_share_nullable_query_semantics() {
        // Causal matrix: beta/GA x skills/versions crosses every distinct DTO;
        // TS null (`field=`) and Python null (omission) converge to None, while
        // non-empty page/source remain values. One missed serde annotation is
        // exposed by its row instead of being hidden by route-level defaults.
        let ga: SkillListParams = serde_urlencoded::from_str("page=&source=").unwrap();
        let beta: BetaSkillListParams = serde_urlencoded::from_str("page=&source=").unwrap();
        let ga_versions: SkillVersionListParams = serde_urlencoded::from_str("page=").unwrap();
        let beta_versions: BetaSkillVersionListParams =
            serde_urlencoded::from_str("page=").unwrap();
        assert_eq!((ga.page, ga.source), (None, None), "GA skills");
        assert_eq!((beta.page, beta.source), (None, None), "Beta skills");
        assert_eq!(ga_versions.page, None, "GA versions");
        assert_eq!(beta_versions.page, None, "Beta versions");

        let populated: SkillListParams =
            serde_urlencoded::from_str("page=skill_1&source=custom").unwrap();
        assert_eq!(populated.page.as_deref(), Some("skill_1"));
        assert_eq!(populated.source.as_deref(), Some("custom"));
    }
}
