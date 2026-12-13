//! Authoritative registry for built-in and dynamically installed modules.

use super::manifest::{
    default_menu_position, ModuleDescriptor, ModuleError, ModuleKind, ModuleStatus,
    PersonalManifest, SubProviderDescriptor,
};
use super::validation::{
    validate_module_id, validate_module_namespace, validate_module_protocol, validate_sub_providers,
};
use std::collections::{HashMap, HashSet};

/// Registry of authoritative built-in and dynamically installed personal modules.
#[derive(Debug, Clone, Default)]
pub struct ModuleRegistry {
    pub(super) modules: HashMap<String, ModuleDescriptor>,
    pub(super) personal_manifests: HashMap<String, PersonalManifest>,
    pub(super) module_configs: HashMap<String, serde_json::Map<String, serde_json::Value>>,
    pub(super) uninstalled: HashSet<String>,
}

fn build_sub_providers(
    grp: Option<&super::manifest::ModuleGroupManifest>,
    status: ModuleStatus,
) -> Result<Option<Vec<SubProviderDescriptor>>, ModuleError> {
    let Some(grp) = grp else {
        return Ok(None);
    };
    validate_sub_providers(&grp.providers)?;
    let desc_list: Vec<SubProviderDescriptor> = grp
        .providers
        .iter()
        .map(|p| {
            let clean_subpath = if p.subpath.is_empty() {
                format!("/{}", p.id.trim())
            } else if !p.subpath.starts_with('/') {
                format!("/{}", p.subpath.trim_end_matches('/'))
            } else {
                p.subpath.trim_end_matches('/').to_string()
            };
            SubProviderDescriptor {
                id: p.id.trim().to_string(),
                name: p.name.clone(),
                subpath: clean_subpath,
                capabilities: p.capabilities.clone(),
                status: if grp.enabled {
                    status
                } else {
                    ModuleStatus::Disabled
                },
                tools: p.tools.clone(),
            }
        })
        .collect();
    Ok(Some(desc_list))
}

fn resolve_personal_icon_and_short_name(
    id: &str,
    icon: Option<String>,
    short_name: Option<String>,
    existing: Option<&ModuleDescriptor>,
) -> (String, Option<String>) {
    let resolved_icon = icon
        .or_else(|| existing.and_then(|e| e.icon.clone()))
        .unwrap_or_else(|| match id {
            "tiktok-studio" | "TikTok-Creator-Studio-Adapter" => "♬".to_string(),
            "facebook-suite" => "ⓕ".to_string(),
            "proxy-guard" => "🛡️".to_string(),
            _ => "◫".to_string(),
        });

    let resolved_short_name = short_name
        .or_else(|| existing.and_then(|e| e.short_name.clone()))
        .or_else(|| match id {
            "tiktok-studio" | "TikTok-Creator-Studio-Adapter" => {
                Some("TikTok Creator Studio".to_string())
            }
            "facebook-suite" => Some("Meta Business Suite".to_string()),
            "proxy-guard" => Some("Proxy Guard".to_string()),
            _ => None,
        });

    (resolved_icon, resolved_short_name)
}

impl ModuleRegistry {
    /// Creates a registry initialized with default built-in platform modules.
    pub fn new() -> Self {
        let mut registry = Self {
            modules: HashMap::new(),
            personal_manifests: HashMap::new(),
            module_configs: HashMap::new(),
            uninstalled: HashSet::new(),
        };

        super::builtins::register_default_builtins(&mut registry);

        registry
    }

    pub(crate) fn insert_builtin_descriptor(&mut self, desc: ModuleDescriptor) {
        self.modules.insert(desc.id.clone(), desc);
    }

    /// Validates and registers an out-of-tree personal module manifest.
    pub fn register_personal_module(
        &mut self,
        mut manifest: PersonalManifest,
    ) -> Result<(), ModuleError> {
        let id = manifest.id.trim().to_string();
        validate_module_id(&id, &self.modules)?;

        let ns = manifest.namespace.trim().trim_end_matches('/').to_string();
        validate_module_namespace(&ns, &manifest.namespace, &id, &self.modules)?;

        validate_module_protocol(&manifest.protocol, &manifest.entrypoint)?;

        let sub_providers = build_sub_providers(manifest.group.as_ref(), ModuleStatus::Enabled)?;
        let next_order = 100 + (self.personal_manifests.len() as i32) * 10;
        let schema = super::catalog_schemas::resolve_personal_config_schema(
            &id,
            &manifest.name,
            &ns,
            Some(&manifest.entrypoint),
            manifest.config_schema.take(),
        );
        manifest.config_schema = Some(schema.clone());
        let (icon, short_name) = resolve_personal_icon_and_short_name(
            &id,
            manifest.icon.clone(),
            manifest.short_name.clone(),
            None,
        );
        let (doc_url, doc_content) = super::catalog::resolve_module_documentation(
            &id,
            &manifest.name,
            &ns,
            &manifest.capabilities,
            manifest.source.as_deref(),
            manifest.doc_url.take(),
            manifest.doc_content.take(),
        );
        manifest.doc_url = doc_url.clone();
        manifest.doc_content = doc_content.clone();
        let desc = ModuleDescriptor {
            id: id.clone(),
            name: manifest.name.clone(),
            short_name,
            namespace: ns.clone(),
            kind: ModuleKind::Personal,
            status: ModuleStatus::Enabled,
            capabilities: manifest.capabilities.clone(),
            version: Some(manifest.version.clone()),
            providers: sub_providers,
            menu_position: default_menu_position(),
            menu_order: next_order,
            icon: Some(icon),
            description: Some(format!(
                "Personal module '{}' routed at {}",
                manifest.name, ns
            )),
            config_url: Some(format!("/modules/{id}/config")),
            settings_tab: Some(id.clone()),
            config_schema: Some(schema),
            source: manifest.source.clone(),
            tools: manifest.tools.clone(),
            doc_url,
            doc_content,
        };

        self.modules.insert(id.clone(), desc);
        self.personal_manifests.insert(id.clone(), manifest);
        self.uninstalled.remove(&id);
        self.sync_module_config_from_disk(&id);
        Ok(())
    }

    /// Upgrades an existing installed personal module with a new manifest.
    /// Preserves existing menu position, menu order, and status (enabled/disabled).
    pub fn upgrade_personal_module(
        &mut self,
        mut manifest: PersonalManifest,
    ) -> Result<ModuleDescriptor, ModuleError> {
        let id = manifest.id.trim().to_string();
        let existing = self
            .modules
            .get(&id)
            .ok_or_else(|| ModuleError::NotFound(id.clone()))?;
        if existing.kind == ModuleKind::BuiltIn {
            return Err(ModuleError::InvalidManifest(format!(
                "Cannot upgrade built-in module '{id}'"
            )));
        }

        let existing_status = existing.status;
        let existing_position = existing.menu_position.clone();
        let existing_order = existing.menu_order;

        let ns = manifest.namespace.trim().trim_end_matches('/').to_string();
        validate_module_namespace(&ns, &manifest.namespace, &id, &self.modules)?;
        validate_module_protocol(&manifest.protocol, &manifest.entrypoint)?;

        let mut sub_providers = build_sub_providers(manifest.group.as_ref(), existing_status)?;
        let group_enabled = manifest.group.as_ref().map(|g| g.enabled).unwrap_or(true);
        if group_enabled {
            if let (Some(ref mut new_list), Some(old_list)) =
                (&mut sub_providers, existing.providers.as_ref())
            {
                for p in new_list.iter_mut() {
                    if let Some(prev) = old_list.iter().find(|o| o.id == p.id) {
                        p.status = prev.status;
                    }
                }
            }
        }
        let schema = super::catalog_schemas::resolve_personal_config_schema(
            &id,
            &manifest.name,
            &ns,
            Some(&manifest.entrypoint),
            manifest.config_schema.take(),
        );
        manifest.config_schema = Some(schema.clone());

        let (icon, short_name) = resolve_personal_icon_and_short_name(
            &id,
            manifest.icon.clone(),
            manifest.short_name.clone(),
            Some(existing),
        );

        let effective_source = manifest.source.clone().or_else(|| existing.source.clone());
        manifest.source = effective_source.clone();

        // Refresh source-derived links when source changes; preserve explicit overrides
        let fallback_existing_url = existing.doc_url.clone().filter(|url| {
            if let Some(old_src) = existing.source.as_ref() {
                if manifest.source.is_some() && manifest.source.as_ref() != Some(old_src) {
                    let derived = format!("{old_src}#readme");
                    if url == &derived {
                        return false;
                    }
                }
            }
            true
        });

        // Regenerate synthesized documentation when metadata changes; preserve caller-supplied content
        let fallback_existing_content = existing.doc_content.clone().filter(|content| {
            !content.contains("Active Toolcase Gateway provider module routed at")
        });

        let (doc_url, doc_content) = super::catalog::resolve_module_documentation(
            &id,
            &manifest.name,
            &ns,
            &manifest.capabilities,
            effective_source.as_deref(),
            manifest.doc_url.take().or(fallback_existing_url),
            manifest.doc_content.take().or(fallback_existing_content),
        );
        manifest.doc_url = doc_url.clone();
        manifest.doc_content = doc_content.clone();

        let desc = ModuleDescriptor {
            id: id.clone(),
            name: manifest.name.clone(),
            short_name,
            namespace: ns.clone(),
            kind: ModuleKind::Personal,
            status: existing_status,
            capabilities: manifest.capabilities.clone(),
            version: Some(manifest.version.clone()),
            providers: sub_providers,
            menu_position: existing_position,
            menu_order: existing_order,
            icon: Some(icon),
            description: Some(format!(
                "Personal module '{}' routed at {}",
                manifest.name, ns
            )),
            config_url: Some(format!("/modules/{id}/config")),
            settings_tab: Some(id.clone()),
            config_schema: Some(schema),
            source: effective_source,
            tools: manifest.tools.clone(),
            doc_url,
            doc_content,
        };

        self.modules.insert(id.clone(), desc.clone());
        self.personal_manifests.insert(id.clone(), manifest);
        self.uninstalled.remove(&id);
        self.sync_module_config_from_disk(&id);
        crate::providers::personal::evict_personal_workers(&id);
        let final_desc = self.modules.get(&id).cloned().unwrap_or(desc);
        Ok(final_desc)
    }

    /// Unregisters an installed personal module by id.
    pub fn unregister_personal_module(
        &mut self,
        id: &str,
    ) -> Result<PersonalManifest, ModuleError> {
        if let Some(desc) = self.modules.get(id) {
            if desc.kind == ModuleKind::BuiltIn {
                return Err(ModuleError::InvalidManifest(format!(
                    "Cannot unregister built-in module '{id}'"
                )));
            }
        } else {
            return Err(ModuleError::NotFound(id.to_string()));
        }

        self.modules.remove(id);
        self.uninstalled.insert(id.to_string());
        crate::providers::personal::evict_personal_workers(id);
        self.personal_manifests
            .remove(id)
            .ok_or_else(|| ModuleError::NotFound(id.to_string()))
    }

    pub fn is_uninstalled(&self, id: &str) -> bool {
        self.uninstalled.contains(id)
    }

    pub fn set_uninstalled(&mut self, ids: Vec<String>) {
        self.uninstalled.extend(ids);
    }

    pub fn clear_uninstalled(&mut self, id: &str) {
        self.uninstalled.remove(id);
    }

    /// Sets the enablement status of a module.
    pub fn set_module_status(&mut self, id: &str, status: ModuleStatus) -> Result<(), ModuleError> {
        let desc = self
            .modules
            .get_mut(id)
            .ok_or_else(|| ModuleError::NotFound(id.to_string()))?;
        desc.status = status;
        if let Some(ref mut providers) = desc.providers {
            for p in providers {
                p.status = status;
            }
        }
        if status == ModuleStatus::Disabled {
            crate::providers::personal::evict_personal_workers(id);
        }
        Ok(())
    }

    /// Sets the enablement status of a specific sub-provider within a module group.
    pub fn set_sub_provider_status(
        &mut self,
        module_id: &str,
        sub_provider_id: &str,
        status: ModuleStatus,
    ) -> Result<(), ModuleError> {
        let desc = self
            .modules
            .get_mut(module_id)
            .ok_or_else(|| ModuleError::NotFound(module_id.to_string()))?;
        let providers = desc.providers.as_mut().ok_or_else(|| {
            ModuleError::NotFound(format!("Module '{module_id}' has no sub-providers"))
        })?;
        let provider = providers
            .iter_mut()
            .find(|p| p.id == sub_provider_id)
            .ok_or_else(|| {
                ModuleError::NotFound(format!(
                    "Sub-provider '{sub_provider_id}' not found in module '{module_id}'"
                ))
            })?;
        provider.status = status;
        Ok(())
    }

    /// Matches a normalized URL path against active module namespaces and sub-providers.
    /// Returns the matched module descriptor and the stripped subpath.
    pub fn match_path<'a>(&'a self, path: &'a str) -> Option<(&'a ModuleDescriptor, &'a str)> {
        self.match_path_with_provider(path)
            .map(|(desc, subpath, _)| (desc, subpath))
    }

    /// Matches a normalized URL path against active module namespaces and sub-providers,
    /// returning the matched module descriptor, subpath, and matched sub-provider if applicable.
    pub fn match_path_with_provider<'a>(
        &'a self,
        path: &'a str,
    ) -> Option<(
        &'a ModuleDescriptor,
        &'a str,
        Option<&'a SubProviderDescriptor>,
    )> {
        let clean = path.split('?').next().unwrap_or(path);
        let trimmed = clean.trim_end_matches('/');

        let mut matched: Option<(
            &'a ModuleDescriptor,
            &'a str,
            Option<&'a SubProviderDescriptor>,
        )> = None;
        let mut longest_len = 0;

        for desc in self.modules.values() {
            let ns_str = desc.namespace.as_str();
            let tt_prefixes = ["/custom/tiktok", "/tiktok", ns_str];
            let fb_prefixes = ["/custom/facebook", "/facebook", ns_str];
            let omni_root_v1_enabled = desc.id == "omniroute"
                && std::env::var("GW_OMNIROUTE_EXPOSE_ROOT_V1")
                    .ok()
                    .is_some_and(|v| {
                        matches!(
                            v.trim().to_ascii_lowercase().as_str(),
                            "1" | "true" | "yes" | "on"
                        )
                    });
            let prefixes: &[&str] = if desc.id == "omniroute" {
                if omni_root_v1_enabled {
                    &[
                        "/ominroute",
                        "/omniroute",
                        "/v1/chat/completions",
                        "/v1/completions",
                        "/v1/embeddings",
                        "/v1/responses",
                        "/v1/models",
                    ]
                } else {
                    &["/ominroute", "/omniroute"]
                }
            } else if desc.id == "jev" {
                &["/jev", "/jev-ai"]
            } else if desc.id == "muse" {
                &["/muse-ai", "/v1/images/generations", "/video/v1/providers"]
            } else if desc.id == "tiktok-studio" || desc.id == "TikTok-Creator-Studio-Adapter" {
                &tt_prefixes
            } else if desc.id == "facebook-suite" || desc.id == "Facebook-Suite" {
                &fb_prefixes
            } else {
                std::slice::from_ref(&ns_str)
            };

            for &ns in prefixes {
                let is_root_v1_omni_alias = desc.id == "omniroute" && ns.starts_with("/v1/");
                let (prefix_matched, subpath) = if is_root_v1_omni_alias && trimmed == ns {
                    (true, trimmed)
                } else if !is_root_v1_omni_alias && trimmed == ns {
                    (true, "")
                } else if !is_root_v1_omni_alias
                    && trimmed.starts_with(ns)
                    && trimmed[ns.len()..].starts_with('/')
                {
                    (true, &trimmed[ns.len()..])
                } else {
                    (false, "")
                };

                if prefix_matched && ns.len() > longest_len {
                    longest_len = ns.len();

                    // Check if a sub-provider matches within the module group (including `/v1/*` and built-in route aliases)
                    let sub_prov = desc.providers.as_ref().and_then(|providers| {
                        providers
                            .iter()
                            .find(|p| sub_provider_matches_route(&desc.id, ns, subpath, p))
                    });

                    matched = Some((desc, subpath, sub_prov));
                }
            }
        }

        matched
    }

    /// Returns a list of all registered module descriptors ordered by `(menu_order, id)`.
    pub fn list_modules(&self) -> Vec<ModuleDescriptor> {
        let mut list: Vec<ModuleDescriptor> = self.modules.values().cloned().collect();
        list.sort_by(|a, b| {
            a.menu_order
                .cmp(&b.menu_order)
                .then_with(|| a.id.cmp(&b.id))
        });
        list
    }

    /// Retrieves a module descriptor by id.
    pub fn get_module(&self, id: &str) -> Option<&ModuleDescriptor> {
        self.modules.get(id)
    }

    /// Returns a reference to all registered module descriptors.
    pub fn modules(&self) -> &HashMap<String, ModuleDescriptor> {
        &self.modules
    }

    /// Retrieves a personal module manifest by id.
    pub fn get_personal_manifest(&self, id: &str) -> Option<&PersonalManifest> {
        self.personal_manifests.get(id)
    }

    /// Exports all personal manifests for persistent storage.
    pub fn export_personal_manifests(&self) -> Vec<PersonalManifest> {
        let mut list: Vec<PersonalManifest> = self.personal_manifests.values().cloned().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// Ensures all registered personal modules have populated `doc_url` and `doc_content`.
    pub fn backfill_all_module_documentation(&mut self) {
        for (id, desc) in self.modules.iter_mut() {
            if desc.kind == ModuleKind::Personal {
                let (url, content) = super::catalog::resolve_module_documentation(
                    id,
                    &desc.name,
                    &desc.namespace,
                    &desc.capabilities,
                    desc.source.as_deref(),
                    desc.doc_url.take(),
                    desc.doc_content.take(),
                );
                desc.doc_url = url.clone();
                desc.doc_content = content.clone();
                let ep = self
                    .personal_manifests
                    .get(id)
                    .map(|m| m.entrypoint.as_str());
                let resolved_schema = super::catalog_schemas::resolve_personal_config_schema(
                    id,
                    &desc.name,
                    &desc.namespace,
                    ep,
                    desc.config_schema.take(),
                );
                let resolved_version = super::catalog_schemas::resolve_personal_version(
                    id,
                    ep,
                    desc.version.as_deref(),
                );
                desc.config_schema = Some(resolved_schema.clone());
                if let Some(ref v) = resolved_version {
                    desc.version = Some(v.clone());
                }
                if let Some(manifest) = self.personal_manifests.get_mut(id) {
                    manifest.doc_url = url;
                    manifest.doc_content = content;
                    manifest.config_schema = Some(resolved_schema);
                    if let Some(v) = resolved_version {
                        manifest.version = v;
                    }
                }
            }
        }
    }

    /// Applies enablement states from configuration.
    pub fn apply_enablement_map(&mut self, map: &HashMap<String, bool>) {
        for (id, enabled) in map {
            if let Some(desc) = self.modules.get_mut(id) {
                let status = if *enabled {
                    ModuleStatus::Enabled
                } else {
                    ModuleStatus::Disabled
                };
                desc.status = status;
                if let Some(ref mut providers) = desc.providers {
                    for p in providers {
                        p.status = status;
                    }
                }
            }
        }
    }
}

fn path_has_segment_prefix(path: &str, prefix: &str) -> bool {
    !prefix.is_empty()
        && (path == prefix || (path.starts_with(prefix) && path[prefix.len()..].starts_with('/')))
}

fn sub_provider_matches_route(
    module_id: &str,
    matched_ns: &str,
    subpath: &str,
    provider: &SubProviderDescriptor,
) -> bool {
    if path_has_segment_prefix(subpath, &provider.subpath) {
        return true;
    }
    let v1_subpath = format!("/v1{}", provider.subpath);
    if path_has_segment_prefix(subpath, &v1_subpath) {
        return true;
    }

    match (module_id, provider.id.as_str()) {
        ("muse", "chat") => {
            subpath == "/v1"
                || path_has_segment_prefix(subpath, "/models")
                || path_has_segment_prefix(subpath, "/v1/models")
        }
        ("muse", "image") => {
            matched_ns == "/v1/images/generations"
                || path_has_segment_prefix(subpath, "/create-image")
                || path_has_segment_prefix(subpath, "/v1/create-image")
                || path_has_segment_prefix(subpath, "/images")
                || path_has_segment_prefix(subpath, "/v1/images")
        }
        ("muse", "video") => {
            matched_ns == "/video/v1/providers"
                || path_has_segment_prefix(subpath, "/create-video")
                || path_has_segment_prefix(subpath, "/v1/create-video")
                || path_has_segment_prefix(subpath, "/videos")
                || path_has_segment_prefix(subpath, "/v1/videos")
        }
        ("jev", "models") => {
            path_has_segment_prefix(subpath, "/models")
                || path_has_segment_prefix(subpath, "/v1/models")
        }
        ("jev", "decisions") => {
            subpath == "/v1"
                || path_has_segment_prefix(subpath, "/decision")
                || path_has_segment_prefix(subpath, "/v1/decision")
                || path_has_segment_prefix(subpath, "/decisions")
                || path_has_segment_prefix(subpath, "/v1/decisions")
                || path_has_segment_prefix(subpath, "/systemone")
                || path_has_segment_prefix(subpath, "/v1/systemone")
                || path_has_segment_prefix(subpath, "/requests")
                || path_has_segment_prefix(subpath, "/v1/requests")
        }
        _ => false,
    }
}
