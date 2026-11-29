//! Single source of truth for the polymorphic generic-FK content-type
//! vocabulary.
//!
//! Every place that resolves a `(content_type_id, object_id)` pair into a human
//! label, or that validates a NetBox-style `app_label.model` token on write,
//! reads from this registry. Native custom-field reads use the same registry.
//! There is exactly one declaration of the
//! `model → table` (and `parent` join for a qualified label) mapping; the
//! resolver, the write-time lookups, the seed migration, and the per-entity
//! allowed-target policies all derive from it.
//!
//! Table / column names below are the ONLY source of dynamic SQL identifiers in
//! [`crate::inventory::infrastructure::persistence::repositories::object_ref_resolver`].
//! They are `&'static str` constants — never user input — so interpolating them
//! into a query is closed-world and injection-free; all UUIDs stay bound.

/// A join from the target table to a parent table, used to build a qualified
/// label (`"<name> @ <parent name>"`, e.g. `"eth0 @ host01"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParentJoin {
    /// FK column on the target table pointing at the parent's `id`.
    pub fk: &'static str,
    /// Parent table whose `name` qualifies the label.
    pub table: &'static str,
}

/// One registered content type: the canonical `app_label.model` token plus the
/// table it materializes from and the optional parent join for a qualified
/// label. Nameless IPAM objects declare their address/prefix label via
/// [`ContentTypeDef::label_expression`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentTypeDef {
    /// NetBox app label, e.g. `"dcim"`.
    pub app_label: &'static str,
    /// NetBox model, e.g. `"interface"`.
    pub model: &'static str,
    /// Backing table, e.g. `"dcim_interface"`.
    pub table: &'static str,
    /// Optional parent join for a qualified label.
    pub parent: Option<ParentJoin>,
}

/// Explicit metadata capabilities for native models whose feature contract is pinned.
#[derive(Debug, Clone, Copy, serde::Serialize, utoipa::ToSchema)]
pub struct ModelCapabilities {
    pub tags: bool,
    pub custom_fields: bool,
    pub change_dates: bool,
}

impl ContentTypeDef {
    /// Unknown feature contracts are not advertised as implemented capabilities.
    #[must_use]
    pub fn capabilities(&self) -> Option<ModelCapabilities> {
        if (self.app_label, self.model) == ("dcim", "sitetype") {
            return Some(ModelCapabilities {
                tags: false,
                custom_fields: true,
                change_dates: false,
            });
        }
        if matches!(
            (self.app_label, self.model),
            (
                "dcim",
                "coolingsource"
                    | "coolingfeed"
                    | "coolingintake"
                    | "coolingoutflow"
                    | "moduletypeprofile"
            ) | ("circuits", "circuitgroupassignment")
                | ("ipam", "vlantranslationpolicy" | "vlantranslationrule")
                | ("circuits", "virtualcircuittermination")
                | ("vpn", "l2vpn" | "l2vpntermination")
        ) {
            return Some(ModelCapabilities {
                tags: true,
                custom_fields: true,
                change_dates: true,
            });
        }
        if self.app_label == "dcim"
            && matches!(
                self.model,
                "modulebaytemplate"
                    | "consoleporttemplate"
                    | "consoleserverporttemplate"
                    | "powerporttemplate"
                    | "poweroutlettemplate"
                    | "interfacetemplate"
                    | "frontporttemplate"
                    | "rearporttemplate"
                    | "devicebaytemplate"
                    | "inventoryitemtemplate"
            )
        {
            return Some(ModelCapabilities {
                tags: false,
                custom_fields: false,
                change_dates: false,
            });
        }
        if self.app_label == "dcim"
            && matches!(
                self.model,
                "coolingintaketemplate" | "coolingoutflowtemplate"
            )
        {
            return Some(ModelCapabilities {
                tags: false,
                custom_fields: false,
                change_dates: true,
            });
        }
        if self.app_label == "inventory"
            && matches!(
                self.model,
                "application" | "dataflow" | "dataflowgroup" | "addressgroup"
            )
        {
            return Some(ModelCapabilities {
                tags: true,
                custom_fields: true,
                change_dates: false,
            });
        }
        self.is_admin_model().then_some(ModelCapabilities {
            tags: false,
            custom_fields: false,
            change_dates: false,
        })
    }
    /// AdminModel does not inherit inventory extras or change-date fields.
    #[must_use]
    pub fn is_admin_model(&self) -> bool {
        self.app_label == "users" && matches!(self.model, "owner" | "ownergroup")
    }
    /// Closed-world SQL label expression for the resolver's `t` table alias.
    ///
    /// A registered table without a `name` column gets its identity from the
    /// column that actually names the row; the arms here are the only place that
    /// mapping lives, so a new omitting table cannot silently resolve `t.name`.
    #[must_use]
    pub fn label_expression(&self) -> &'static str {
        match (self.app_label, self.model) {
            ("circuits", "circuit" | "virtualcircuit") => "t.cid::text",
            ("dcim", "devicetype" | "moduletype" | "racktype") => "t.model::text",
            ("dcim", "module") => "COALESCE(NULLIF(t.serial, ''), t.id::text)",
            ("circuits", "circuitgroupassignment") => "t.member_id::text",
            ("circuits", "circuittermination") => "t.term_side::text || ' · ' || t.id::text",
            ("circuits", "virtualcircuittermination") => "t.role::text || ' · ' || t.id::text",
            ("circuits", "provideraccount") => "COALESCE(NULLIF(t.name, ''), t.account)::text",
            ("vpn", "l2vpntermination") => "t.assigned_object_id::text",
            ("vpn", "tunneltermination") => "t.role::text",
            ("dcim", "cable") => "COALESCE(NULLIF(t.label, ''), t.id::text)",
            ("dcim", "macaddress") => "t.mac_address::text",
            ("dcim", "rackreservation") => "t.units::text",
            ("tenancy", "contactassignment") => "t.object_id::text",
            ("ipam", "fhrpgroupassignment") => "t.interface_id::text",
            ("ipam", "ipaddress") => "t.address::text",
            ("ipam", "vlantranslationrule") => "t.local_vid::text || ' → ' || t.remote_vid::text",
            ("ipam", "prefix" | "aggregate") => "t.prefix::text",
            ("ipam", "asn") => "t.asn::text",
            ("ipam", "iprange") => "t.start_address::text || ' – ' || t.end_address::text",
            ("wireless", "wirelesslan" | "wirelesslink") => "t.ssid::text",
            ("ipam", "fhrpgroup") => {
                "COALESCE(NULLIF(t.name, ''), t.protocol || ' ' || t.group_id::text)"
            }
            _ => "t.name::text",
        }
    }
    /// Physical column used by [`Self::label_expression`] for schema-drift checks.
    #[must_use]
    pub fn label_column(&self) -> &'static str {
        match (self.app_label, self.model) {
            ("circuits", "circuit" | "virtualcircuit") => "cid",
            ("dcim", "devicetype" | "moduletype" | "racktype") => "model",
            ("dcim", "module") => "serial",
            ("circuits", "circuitgroupassignment") => "member_id",
            ("circuits", "circuittermination") => "term_side",
            ("circuits", "virtualcircuittermination") => "role",
            ("vpn", "l2vpntermination") => "assigned_object_id",
            ("vpn", "tunneltermination") => "role",
            ("dcim", "cable") => "label",
            ("dcim", "macaddress") => "mac_address",
            ("dcim", "rackreservation") => "units",
            ("tenancy", "contactassignment") => "object_id",
            ("ipam", "fhrpgroupassignment") => "interface_id",
            ("ipam", "ipaddress") => "address",
            ("ipam", "vlantranslationrule") => "local_vid",
            ("ipam", "prefix" | "aggregate") => "prefix",
            ("ipam", "asn") => "asn",
            ("ipam", "iprange") => "start_address",
            ("wireless", "wirelesslan" | "wirelesslink") => "ssid",
            _ => "name",
        }
    }
    /// The canonical `app_label.model` token.
    #[must_use]
    pub fn token(&self) -> String {
        format!("{}.{}", self.app_label, self.model)
    }
}

/// Build the canonical `app_label.model` token from two segments.
#[must_use]
pub fn token(app_label: &str, model: &str) -> String {
    format!("{app_label}.{model}")
}

/// The full registry. This is the only place `model → table` mappings live.
pub const CONTENT_TYPES: &[ContentTypeDef] = &[
    ContentTypeDef {
        app_label: "circuits",
        model: "virtualcircuittermination",
        table: "circuits_virtualcircuittermination",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "l2vpn",
        table: "vpn_l2vpn",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "l2vpntermination",
        table: "vpn_l2vpntermination",
        parent: Some(ParentJoin {
            fk: "l2vpn_id",
            table: "vpn_l2vpn",
        }),
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "ikepolicy",
        table: "vpn_ikepolicy",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "ikeproposal",
        table: "vpn_ikeproposal",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "ipsecpolicy",
        table: "vpn_ipsecpolicy",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "ipsecprofile",
        table: "vpn_ipsecprofile",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "ipsecproposal",
        table: "vpn_ipsecproposal",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "tunnel",
        table: "vpn_tunnel",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "tunnelgroup",
        table: "vpn_tunnelgroup",
        parent: None,
    },
    ContentTypeDef {
        app_label: "vpn",
        model: "tunneltermination",
        table: "vpn_tunneltermination",
        parent: Some(ParentJoin {
            fk: "tunnel_id",
            table: "vpn_tunnel",
        }),
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "vlantranslationpolicy",
        table: "ipam_vlantranslationpolicy",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "vlantranslationrule",
        table: "ipam_vlantranslationrule",
        parent: Some(ParentJoin {
            fk: "policy_id",
            table: "ipam_vlantranslationpolicy",
        }),
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "circuitgroupassignment",
        table: "circuits_circuitgroupassignment",
        parent: Some(ParentJoin {
            fk: "group_id",
            table: "circuits_circuitgroup",
        }),
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "circuit",
        table: "circuits_circuit",
        parent: None,
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "virtualcircuit",
        table: "circuits_virtualcircuit",
        parent: None,
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "provider",
        table: "circuits_provider",
        parent: None,
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "provideraccount",
        table: "circuits_provideraccount",
        parent: Some(ParentJoin {
            fk: "provider_id",
            table: "circuits_provider",
        }),
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "providernetwork",
        table: "circuits_providernetwork",
        parent: Some(ParentJoin {
            fk: "provider_id",
            table: "circuits_provider",
        }),
    },
    // Physical public CRUD tables that the registry previously omitted, so an
    // ObjectRef to them resolved no label. Their routes and repositories already
    // exist; only the closed-world `model → table` entry was missing (PIP-367).
    ContentTypeDef {
        app_label: "circuits",
        model: "circuitgroup",
        table: "circuits_circuitgroup",
        parent: None,
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "circuittermination",
        table: "circuits_circuittermination",
        parent: None,
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "circuittype",
        table: "circuits_circuittype",
        parent: None,
    },
    ContentTypeDef {
        app_label: "circuits",
        model: "virtualcircuittype",
        table: "circuits_virtualcircuittype",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "moduletypeprofile",
        table: "dcim_moduletypeprofile",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "modulebaytemplate",
        table: "dcim_modulebaytemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "consoleporttemplate",
        table: "dcim_consoleporttemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "consoleserverporttemplate",
        table: "dcim_consoleserverporttemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "powerporttemplate",
        table: "dcim_powerporttemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "poweroutlettemplate",
        table: "dcim_poweroutlettemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "interfacetemplate",
        table: "dcim_interfacetemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "frontporttemplate",
        table: "dcim_frontporttemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "rearporttemplate",
        table: "dcim_rearporttemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "devicebaytemplate",
        table: "dcim_devicebaytemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "inventoryitemtemplate",
        table: "dcim_inventoryitemtemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "cable",
        table: "dcim_cable",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "inventoryitemrole",
        table: "dcim_inventoryitemrole",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "macaddress",
        table: "dcim_macaddress",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "powerpanel",
        table: "dcim_powerpanel",
        parent: Some(ParentJoin {
            fk: "site_id",
            table: "dcim_site",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "powerfeed",
        table: "dcim_powerfeed",
        parent: Some(ParentJoin {
            fk: "power_panel_id",
            table: "dcim_powerpanel",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "rackreservation",
        table: "dcim_rackreservation",
        parent: Some(ParentJoin {
            fk: "rack_id",
            table: "dcim_rack",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "rackrole",
        table: "dcim_rackrole",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "racktype",
        table: "dcim_racktype",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "virtualchassis",
        table: "dcim_virtualchassis",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "virtualdevicecontext",
        table: "dcim_virtualdevicecontext",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "coolingsource",
        table: "dcim_coolingsource",
        parent: Some(ParentJoin {
            fk: "site_id",
            table: "dcim_site",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "coolingfeed",
        table: "dcim_coolingfeed",
        parent: Some(ParentJoin {
            fk: "cooling_source_id",
            table: "dcim_coolingsource",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "coolingintake",
        table: "dcim_coolingintake",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "coolingoutflow",
        table: "dcim_coolingoutflow",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "coolingintaketemplate",
        table: "dcim_coolingintaketemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "coolingoutflowtemplate",
        table: "dcim_coolingoutflowtemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "wireless",
        model: "wirelesslangroup",
        table: "wireless_wirelesslangroup",
        parent: None,
    },
    ContentTypeDef {
        app_label: "wireless",
        model: "wirelesslan",
        table: "wireless_wirelesslan",
        parent: None,
    },
    ContentTypeDef {
        app_label: "wireless",
        model: "wirelesslink",
        table: "wireless_wirelesslink",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "fhrpgroup",
        table: "ipam_fhrpgroup",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "fhrpgroupassignment",
        table: "ipam_fhrpgroupassignment",
        parent: None,
    },
    ContentTypeDef {
        app_label: "users",
        model: "owner",
        table: "users_owner",
        parent: None,
    },
    ContentTypeDef {
        app_label: "users",
        model: "ownergroup",
        table: "users_ownergroup",
        parent: None,
    },
    // dcim — top-level, no parent.
    ContentTypeDef {
        app_label: "dcim",
        model: "moduletype",
        table: "dcim_moduletype",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "module",
        table: "dcim_module",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "modulebaytype",
        table: "dcim_modulebaytype",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "rackgroup",
        table: "dcim_rackgroup",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "cablebundle",
        table: "dcim_cablebundle",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "device",
        table: "dcim_device",
        parent: None,
    },
    // Device-type graph and catalogue rows that are public inventory entities.
    ContentTypeDef {
        app_label: "dcim",
        model: "devicerole",
        table: "dcim_devicerole",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "devicetype",
        table: "dcim_devicetype",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "manufacturer",
        table: "dcim_manufacturer",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "platform",
        table: "dcim_platform",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "site",
        table: "dcim_site",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "sitetype",
        table: "dcim_sitetype",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "region",
        table: "dcim_region",
        parent: None,
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "sitegroup",
        table: "dcim_sitegroup",
        parent: None,
    },
    // dcim — parented by site.
    ContentTypeDef {
        app_label: "dcim",
        model: "location",
        table: "dcim_location",
        parent: Some(ParentJoin {
            fk: "site_id",
            table: "dcim_site",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "rack",
        table: "dcim_rack",
        parent: Some(ParentJoin {
            fk: "site_id",
            table: "dcim_site",
        }),
    },
    // dcim — parented by device.
    ContentTypeDef {
        app_label: "dcim",
        model: "interface",
        table: "dcim_interface",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "consoleport",
        table: "dcim_consoleport",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "consoleserverport",
        table: "dcim_consoleserverport",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "powerport",
        table: "dcim_powerport",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "poweroutlet",
        table: "dcim_poweroutlet",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "frontport",
        table: "dcim_frontport",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "rearport",
        table: "dcim_rearport",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "devicebay",
        table: "dcim_devicebay",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "modulebay",
        table: "dcim_modulebay",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    ContentTypeDef {
        app_label: "dcim",
        model: "inventoryitem",
        table: "dcim_inventoryitem",
        parent: Some(ParentJoin {
            fk: "device_id",
            table: "dcim_device",
        }),
    },
    // virtualization.
    ContentTypeDef {
        app_label: "virtualization",
        model: "virtualmachine",
        table: "virtualization_virtualmachine",
        parent: None,
    },
    ContentTypeDef {
        app_label: "virtualization",
        model: "vminterface",
        table: "virtualization_vminterface",
        parent: Some(ParentJoin {
            fk: "virtual_machine_id",
            table: "virtualization_virtualmachine",
        }),
    },
    ContentTypeDef {
        app_label: "virtualization",
        model: "cluster",
        table: "virtualization_cluster",
        parent: None,
    },
    ContentTypeDef {
        app_label: "virtualization",
        model: "clustergroup",
        table: "virtualization_clustergroup",
        parent: None,
    },
    ContentTypeDef {
        app_label: "virtualization",
        model: "clustertype",
        table: "virtualization_clustertype",
        parent: None,
    },
    ContentTypeDef {
        app_label: "virtualization",
        model: "virtualdisk",
        table: "virtualization_virtualdisk",
        parent: Some(ParentJoin {
            fk: "virtual_machine_id",
            table: "virtualization_virtualmachine",
        }),
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "vlan",
        table: "ipam_vlan",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "ipaddress",
        table: "ipam_ipaddress",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "prefix",
        table: "ipam_prefix",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "service",
        table: "ipam_service",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "aggregate",
        table: "ipam_aggregate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "asn",
        table: "ipam_asn",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "asnrange",
        table: "ipam_asnrange",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "iprange",
        table: "ipam_iprange",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "rir",
        table: "ipam_rir",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "role",
        table: "ipam_role",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "routetarget",
        table: "ipam_routetarget",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "servicetemplate",
        table: "ipam_servicetemplate",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "vlangroup",
        table: "ipam_vlangroup",
        parent: None,
    },
    ContentTypeDef {
        app_label: "ipam",
        model: "vrf",
        table: "ipam_vrf",
        parent: None,
    },
    ContentTypeDef {
        app_label: "virtualization",
        model: "virtualmachinetype",
        table: "virtualization_virtualmachinetype",
        parent: None,
    },
    // tenancy.
    ContentTypeDef {
        app_label: "tenancy",
        model: "tenant",
        table: "tenancy_tenant",
        parent: None,
    },
    ContentTypeDef {
        app_label: "tenancy",
        model: "contact",
        table: "tenancy_contact",
        parent: None,
    },
    ContentTypeDef {
        app_label: "tenancy",
        model: "contactassignment",
        table: "tenancy_contactassignment",
        parent: Some(ParentJoin {
            fk: "contact_id",
            table: "tenancy_contact",
        }),
    },
    ContentTypeDef {
        app_label: "tenancy",
        model: "contactgroup",
        table: "tenancy_contactgroup",
        parent: None,
    },
    ContentTypeDef {
        app_label: "tenancy",
        model: "contactrole",
        table: "tenancy_contactrole",
        parent: None,
    },
    ContentTypeDef {
        app_label: "tenancy",
        model: "tenantgroup",
        table: "tenancy_tenantgroup",
        parent: None,
    },
    // inventory catalog (0016).
    ContentTypeDef {
        app_label: "inventory",
        model: "applicationrole",
        table: "inventory_application_role",
        parent: None,
    },
    ContentTypeDef {
        app_label: "inventory",
        model: "application",
        table: "inventory_application",
        parent: None,
    },
    ContentTypeDef {
        app_label: "inventory",
        model: "dataflowgroup",
        table: "inventory_dataflow_group",
        parent: None,
    },
    ContentTypeDef {
        app_label: "inventory",
        model: "addressgroup",
        table: "inventory_address_group",
        parent: None,
    },
    ContentTypeDef {
        app_label: "inventory",
        model: "dataflow",
        table: "inventory_dataflow",
        parent: None,
    },
    // Native Tag rows are stored in `inventory_tag`, not an `extras_` table.
    ContentTypeDef {
        app_label: "extras",
        model: "tag",
        table: "inventory_tag",
        parent: None,
    },
];

/// Coarse Inventory actions a public content type's routes expose, as canonical
/// access-control action wire names (`Action::as_str`).
///
/// The shared [`crate::access_control::domain::ResourceType::Inventory`]
/// governance also carries `execute` and `secret`; they are not part of this
/// default CRUD set. A per-type declaration adds them only where a dedicated
/// enforcement site exists, such as FHRP authentication-key reveal.
pub const COARSE_INVENTORY_ACTIONS: &[&str] = &["read", "create", "update", "delete"];

/// Whether a public content type has adopted a typed, `object_type`-discriminated
/// row projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedScoping {
    /// The type's enforcement routes supply the row's canonical `object_type`
    /// and its attribute facets, so an `attributes.object_type` constraint
    /// naming it is meaningful and accepted at policy write time.
    Adopted,
    /// Only read projections currently enforce typed attributes; mutation
    /// policies cannot be authored until their persisted-row gates are wired.
    ReadOnly,
    /// The type is a known public inventory entity served by coarse Inventory
    /// access only. Typed attribute constraints naming it are rejected: no
    /// route supplies the row attributes a deny would need in order to fire.
    Coarse,
}

/// One public inventory content type's policy facts.
///
/// `token` must resolve through [`by_token`]; the matrix adds policy facts to
/// the registry, it never introduces a second `model → table` mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InventoryTypePolicy {
    /// Canonical `app_label.model` token.
    pub token: &'static str,
    /// Coarse actions the public routes expose for this type, as canonical
    /// access-control action wire names.
    pub actions: &'static [&'static str],
    /// Whether typed `object_type` scoping is adopted for this type.
    pub scoping: TypedScoping,
    /// Object-attribute keys this type's row projection supplies (excluding the
    /// `object_type` discriminator). Empty means the projection carries only the
    /// discriminator. For a [`TypedScoping::Coarse`] type these keys document the
    /// intended projection; they are not advertised for authoring until the
    /// type is adopted.
    pub attribute_keys: &'static [&'static str],
}

/// The resolved policy contract of a public content type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedInventoryTypePolicy {
    pub actions: &'static [&'static str],
    pub scoping: TypedScoping,
    pub attribute_keys: &'static [&'static str],
}

impl ResolvedInventoryTypePolicy {
    #[must_use]
    pub fn typed_actions(self) -> &'static [&'static str] {
        match self.scoping {
            TypedScoping::Adopted => self.actions,
            TypedScoping::ReadOnly => &["read"],
            TypedScoping::Coarse => &[],
        }
    }
}

/// Per-public-type policy declarations. This is the canonical replacement for
/// the former hand-maintained Inventory object-type allow list: the write-path
/// validator and the typed visibility compiler read their type contract here.
///
/// Coverage is complete over every registered inventory content type: a type
/// without an explicit row resolves through [`inventory_type_policy`] as a
/// coarse public type with the shared CRUD action set and no typed projection.
/// An explicit row only adds the typed-scoping adoption and the attribute keys
/// the type's row projection can supply. Admin-owned models are registered for
/// label resolution only and carry no inventory policy.
pub const INVENTORY_TYPE_POLICIES: &[InventoryTypePolicy] = &[
    InventoryTypePolicy {
        token: "ipam.fhrpgroup",
        actions: &["create", "read", "update", "delete", "secret"],
        scoping: TypedScoping::Adopted,
        attribute_keys: &["protocol"],
    },
    // Typed scoping is adopted today: the enforcement routes supply the row's
    // object_type and the declared attribute keys.
    InventoryTypePolicy {
        token: "dcim.consoleporttemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id", "module_type_id"],
    },
    InventoryTypePolicy {
        token: "dcim.consoleserverporttemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id", "module_type_id"],
    },
    InventoryTypePolicy {
        token: "dcim.powerporttemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id", "module_type_id"],
    },
    InventoryTypePolicy {
        token: "dcim.poweroutlettemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id", "module_type_id", "power_port_id"],
    },
    InventoryTypePolicy {
        token: "dcim.interfacetemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id", "module_type_id", "bridge_id"],
    },
    InventoryTypePolicy {
        token: "dcim.frontporttemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id", "module_type_id"],
    },
    InventoryTypePolicy {
        token: "dcim.rearporttemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id", "module_type_id"],
    },
    InventoryTypePolicy {
        token: "dcim.devicebaytemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id"],
    },
    InventoryTypePolicy {
        token: "dcim.inventoryitemtemplate",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["device_type_id", "manufacturer_id", "parent_id", "role_id"],
    },
    InventoryTypePolicy {
        token: "extras.tag",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Adopted,
        attribute_keys: &["object_types"],
    },
    // Known public types whose typed row projection is declared but not adopted:
    // authoring stays closed until the actual route supplies the keys. Flipping
    // `scoping` to `Adopted` is the whole adoption change; the keys below are
    // the projection contract, not a second field registry.
    InventoryTypePolicy {
        token: "dcim.device",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::ReadOnly,
        attribute_keys: &["site_id", "role_id", "tenant_id", "status"],
    },
    InventoryTypePolicy {
        token: "virtualization.virtualmachine",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::ReadOnly,
        attribute_keys: &["site_id", "role_id", "tenant_id", "status"],
    },
    InventoryTypePolicy {
        token: "dcim.site",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::ReadOnly,
        attribute_keys: &["tenant_id", "status"],
    },
    InventoryTypePolicy {
        token: "ipam.prefix",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::ReadOnly,
        attribute_keys: &["tenant_id", "status"],
    },
    InventoryTypePolicy {
        token: "ipam.ipaddress",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::ReadOnly,
        attribute_keys: &["tenant_id", "status"],
    },
    InventoryTypePolicy {
        token: "tenancy.tenant",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Coarse,
        attribute_keys: &[],
    },
    InventoryTypePolicy {
        token: "dcim.region",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Coarse,
        attribute_keys: &[],
    },
    InventoryTypePolicy {
        token: "virtualization.cluster",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Coarse,
        attribute_keys: &["tenant_id"],
    },
    InventoryTypePolicy {
        token: "dcim.devicerole",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Coarse,
        attribute_keys: &[],
    },
    InventoryTypePolicy {
        token: "dcim.platform",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Coarse,
        attribute_keys: &[],
    },
    InventoryTypePolicy {
        token: "dcim.devicetype",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Coarse,
        attribute_keys: &[],
    },
    InventoryTypePolicy {
        token: "dcim.manufacturer",
        actions: COARSE_INVENTORY_ACTIONS,
        scoping: TypedScoping::Coarse,
        attribute_keys: &[],
    },
];

/// Look up the policy contract for a canonical public inventory type token.
///
/// An explicit [`INVENTORY_TYPE_POLICIES`] row wins. Every other registered
/// inventory content type resolves as a coarse public type: this derives matrix
/// coverage from the object-ref registry instead of maintaining a second token
/// list, so completing the registry (a forward migration) completes the matrix.
/// A token that is not registered stays unknown and fails closed.
///
/// Admin-owned models ([`ContentTypeDef::is_admin_model`]) are registered because
/// their rows must resolve labels, but they are not an inventory class and have
/// no inventory content-type policy: no per-type action is advertised for
/// authoring and no typed projection is claimed. Their routes stay governed by
/// the coarse Inventory resource type, so this removes a per-type claim, not a
/// permission.
#[must_use]
pub fn inventory_type_policy(token: &str) -> Option<ResolvedInventoryTypePolicy> {
    if let Some(policy) = INVENTORY_TYPE_POLICIES
        .iter()
        .find(|policy| policy.token == token)
    {
        return Some(ResolvedInventoryTypePolicy {
            actions: policy.actions,
            scoping: policy.scoping,
            attribute_keys: policy.attribute_keys,
        });
    }
    by_token(token)
        .filter(|definition| !definition.is_admin_model())
        .map(|_| ResolvedInventoryTypePolicy {
            actions: COARSE_INVENTORY_ACTIONS,
            scoping: TypedScoping::Coarse,
            attribute_keys: &[],
        })
}

/// Object-attribute keys the typed projection of `token` supplies, or `None`
/// when the token is not a registered public inventory type.
#[must_use]
pub fn inventory_type_attribute_keys(token: &str) -> Option<&'static [&'static str]> {
    inventory_type_policy(token).map(|policy| policy.attribute_keys)
}

/// Whether `action` (canonical `Action::as_str` value) is exposed for `token`.
///
/// Unknown tokens and unknown actions are `false`; a per-type row never inherits
/// an action from the coarse Inventory resource type.
#[must_use]
pub fn inventory_type_allows_coarse_action(token: &str, action: &str) -> bool {
    inventory_type_policy(token).is_some_and(|policy| policy.actions.contains(&action))
}

/// Whether typed `object_type`-discriminated scoping is adopted for `token`.
#[must_use]
pub fn inventory_typed_scoping_is_adopted(token: &str) -> bool {
    inventory_type_policy(token).is_some_and(|policy| !policy.typed_actions().is_empty())
}

/// Look up a registry def by its canonical `app_label.model` token.
#[must_use]
pub fn by_token(token: &str) -> Option<&'static ContentTypeDef> {
    CONTENT_TYPES.iter().find(|def| {
        def.app_label.len() + 1 + def.model.len() == token.len() && {
            let mut parts = token.splitn(2, '.');
            parts.next() == Some(def.app_label) && parts.next() == Some(def.model)
        }
    })
}

/// Look up a registry def by split `(app_label, model)` segments.
#[must_use]
pub fn by_app_model(app_label: &str, model: &str) -> Option<&'static ContentTypeDef> {
    CONTENT_TYPES
        .iter()
        .find(|def| def.app_label == app_label && def.model == model)
}

// ---------------------------------------------------------------------------
// Per-entity allowed-target subsets (per-field policy, not schema).
//
// Validation on write is two gates: (a) token ∈ registry AND (b) token ∈ the
// entity's allowed subset. "Registered" never implies "assignable here".
// ---------------------------------------------------------------------------

/// `dcim_macaddress.assigned_object` allowed targets.
pub const MAC_ASSIGNED_OBJECT_TYPES: &[&str] = &["dcim.interface", "virtualization.vminterface"];

/// `vpn_tunneltermination.termination` allowed targets.
pub const TUNNEL_TERMINATION_OBJECT_TYPES: &[&str] =
    &["dcim.interface", "virtualization.vminterface"];

/// `ipam_service.parent_object` allowed targets.
pub const SERVICE_PARENT_OBJECT_TYPES: &[&str] = &[
    "dcim.device",
    "virtualization.virtualmachine",
    "ipam.fhrpgroup",
];

/// `ipam_ipaddress.assigned_object` allowed targets.
pub const IP_ASSIGNED_OBJECT_TYPES: &[&str] = &[
    "dcim.interface",
    "virtualization.vminterface",
    "ipam.fhrpgroup",
];

/// `ipam_vlangroup.scope` allowed targets.
pub const VLAN_GROUP_SCOPE_OBJECT_TYPES: &[&str] = &[
    "dcim.region",
    "dcim.sitegroup",
    "dcim.site",
    "dcim.location",
    "dcim.rack",
    "virtualization.cluster",
    "virtualization.clustergroup",
];

/// `dcim_inventoryitem.component` allowed targets.
pub const INVENTORY_ITEM_COMPONENT_OBJECT_TYPES: &[&str] = &[
    "dcim.consoleport",
    "dcim.consoleserverport",
    "dcim.powerport",
    "dcim.poweroutlet",
    "dcim.frontport",
    "dcim.rearport",
    "dcim.interface",
];

/// `dcim_inventoryitemtemplate.component` allowed targets: upstream
/// `MODULAR_COMPONENT_TEMPLATE_MODELS`, which includes the two specialized
/// cooling templates but excludes device bays, inventory items and module bays.
pub const INVENTORY_ITEM_TEMPLATE_COMPONENT_OBJECT_TYPES: &[&str] = &[
    "dcim.consoleporttemplate",
    "dcim.consoleserverporttemplate",
    "dcim.powerporttemplate",
    "dcim.poweroutlettemplate",
    "dcim.interfacetemplate",
    "dcim.frontporttemplate",
    "dcim.rearporttemplate",
    "dcim.coolingintaketemplate",
    "dcim.coolingoutflowtemplate",
];

/// `tenancy_contactassignment.object` allowed targets.
///
/// Contact assignment validation and hydration use this registry subset directly.
pub const CONTACT_ASSIGNMENT_OBJECT_TYPES: &[&str] = &[
    "vpn.l2vpn",
    "dcim.site",
    "dcim.region",
    "dcim.device",
    "tenancy.tenant",
    "virtualization.cluster",
    "virtualization.virtualmachine",
    "inventory.application",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_chain_labels_use_native_columns_and_parent() {
        let provider = by_token("circuits.provider").unwrap();
        assert_eq!(provider.table, "circuits_provider");
        assert_eq!(provider.label_expression(), "t.name::text");
        assert_eq!(provider.parent, None);

        for (model, table, expression) in [
            (
                "provideraccount",
                "circuits_provideraccount",
                "COALESCE(NULLIF(t.name, ''), t.account)::text",
            ),
            (
                "providernetwork",
                "circuits_providernetwork",
                "t.name::text",
            ),
        ] {
            let def = by_token(&format!("circuits.{model}")).unwrap();
            assert_eq!(def.table, table);
            assert_eq!(def.label_expression(), expression);
            assert_eq!(
                def.parent,
                Some(ParentJoin {
                    fk: "provider_id",
                    table: "circuits_provider"
                })
            );
        }
    }

    #[test]
    fn by_token_round_trips_every_def() {
        for def in CONTENT_TYPES {
            let token = def.token();
            let found = by_token(&token).expect("registered token must resolve");
            assert_eq!(found, def, "by_token({token}) returned a different def");
        }
    }

    #[test]
    fn by_token_rejects_unknown_and_malformed() {
        assert!(by_token("dcim.sites").is_none(), "pluralised token");
        assert!(by_token("dcim.interface.extra").is_none(), "three segments");
        assert!(by_token("interface").is_none(), "missing app_label");
        assert!(by_token("").is_none(), "empty");
        assert!(by_token("dcim.").is_none(), "empty model");
    }

    #[test]
    fn every_def_has_non_empty_table_and_segments() {
        for def in CONTENT_TYPES {
            assert!(!def.app_label.is_empty(), "empty app_label");
            assert!(!def.model.is_empty(), "empty model");
            assert!(!def.table.is_empty(), "empty table for {}", def.token());
            // The table is interpolated as a SQL identifier; keep it closed-world.
            // `TABLE` is the physical owner of the row, which is not always named
            // after `app_label` (`extras.tag` lives in `inventory_tag`).
            assert!(
                def.table
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
                "table {} of {} is not a closed-world SQL identifier",
                def.table,
                def.token()
            );
            if let Some(parent) = def.parent {
                assert!(!parent.fk.is_empty(), "empty parent fk for {}", def.token());
                assert!(
                    !parent.table.is_empty(),
                    "empty parent table for {}",
                    def.token()
                );
            }
        }
    }

    #[test]
    fn tokens_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for def in CONTENT_TYPES {
            assert!(seen.insert(def.token()), "duplicate token {}", def.token());
        }
    }

    /// Every per-entity subset must reference only registered tokens.
    #[test]
    fn every_subset_token_is_registered() {
        let subsets: &[(&str, &[&str])] = &[
            ("mac.assigned_object", MAC_ASSIGNED_OBJECT_TYPES),
            ("tunnel.termination", TUNNEL_TERMINATION_OBJECT_TYPES),
            ("service.parent_object", SERVICE_PARENT_OBJECT_TYPES),
            ("vlan_group.scope", VLAN_GROUP_SCOPE_OBJECT_TYPES),
            (
                "inventory_item.component",
                INVENTORY_ITEM_COMPONENT_OBJECT_TYPES,
            ),
            (
                "inventory_item_template.component",
                INVENTORY_ITEM_TEMPLATE_COMPONENT_OBJECT_TYPES,
            ),
            ("contact_assignment.object", CONTACT_ASSIGNMENT_OBJECT_TYPES),
        ];
        for (label, subset) in subsets {
            for token in *subset {
                assert!(
                    by_token(token).is_some(),
                    "{label}: token {token:?} is not in the registry"
                );
            }
        }
    }

    /// The policy matrix adds facts to the registry; it must never invent a
    /// second `model → table` mapping or duplicate a token.
    #[test]
    fn policy_matrix_tokens_are_registered_and_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for policy in INVENTORY_TYPE_POLICIES {
            assert!(
                seen.insert(policy.token),
                "duplicate policy declaration for {}",
                policy.token
            );
            assert!(
                by_token(policy.token).is_some(),
                "policy matrix token {} is not registered",
                policy.token
            );
            assert!(
                !policy.actions.is_empty(),
                "{} declares no coarse action",
                policy.token
            );
        }
    }

    /// These public tokens were missing from the object-reference registry. Each
    /// resolves to its real table and label column, so a generic reference is
    /// never labelled from the wrong table.
    #[test]
    fn newly_registered_public_tokens_resolve_their_canonical_tables() {
        for (token, table, label_expression) in [
            ("dcim.devicerole", "dcim_devicerole", "t.name::text"),
            ("dcim.devicetype", "dcim_devicetype", "t.model::text"),
            ("dcim.manufacturer", "dcim_manufacturer", "t.name::text"),
            ("dcim.platform", "dcim_platform", "t.name::text"),
            ("extras.tag", "inventory_tag", "t.name::text"),
        ] {
            let def = by_token(token).expect("registered public token");
            assert_eq!(def.table, table, "table drift for {token}");
            assert_eq!(
                def.label_expression(),
                label_expression,
                "label expression drift for {token}"
            );
        }
    }

    #[test]
    fn only_adopted_types_claim_typed_scoping() {
        assert!(inventory_typed_scoping_is_adopted("dcim.interfacetemplate"));
        assert!(inventory_typed_scoping_is_adopted("extras.tag"));
        let host = inventory_type_policy("dcim.device").expect("host policy");
        assert!(inventory_typed_scoping_is_adopted("dcim.device"));
        assert_eq!(host.typed_actions(), &["read"]);
        assert!(host.actions.contains(&"update"));
        // Registered content type without an explicit declaration.
        assert!(!inventory_typed_scoping_is_adopted("dcim.rack"));
        assert!(!inventory_typed_scoping_is_adopted("dcim.not-a-type"));
    }

    #[test]
    fn coarse_actions_never_include_inventory_wide_capabilities() {
        for token in ["dcim.device", "dcim.rack"] {
            assert!(inventory_type_allows_coarse_action(token, "read"));
            assert!(inventory_type_allows_coarse_action(token, "create"));
            assert!(inventory_type_allows_coarse_action(token, "update"));
            assert!(inventory_type_allows_coarse_action(token, "delete"));
            for action in ["execute", "secret", "connect", "observe"] {
                assert!(
                    !inventory_type_allows_coarse_action(token, action),
                    "{token} must not inherit {action} from the coarse resource type"
                );
            }
        }
        assert!(!inventory_type_allows_coarse_action(
            "dcim.not-a-type",
            "read"
        ));
        assert!(!inventory_type_allows_coarse_action("", "read"));
    }

    /// Matrix coverage derives from the object-ref registry for every inventory
    /// class, so no registered inventory content type is silently unknown to the
    /// typed compiler. An admin-owned model is registered so its rows resolve a
    /// label, but it is not an inventory class: it resolves no policy, so
    /// authoring cannot advertise per-type inventory actions for it.
    #[test]
    fn every_registered_inventory_content_type_resolves_a_policy_contract() {
        for def in CONTENT_TYPES {
            let token = def.token();
            if def.is_admin_model() {
                assert!(
                    inventory_type_policy(&token).is_none(),
                    "{token} is an admin model and must not advertise a content-type policy"
                );
                assert!(inventory_type_attribute_keys(&token).is_none());
                assert!(!inventory_type_allows_coarse_action(&token, "read"));
                // The registry still owns its label resolution.
                assert_eq!(by_token(&token), Some(def));
                continue;
            }
            let policy = inventory_type_policy(&token)
                .unwrap_or_else(|| panic!("{token} must resolve a coarse contract"));
            assert!(!policy.actions.is_empty(), "{token} declares no action");
            assert_eq!(
                inventory_type_attribute_keys(&token),
                Some(policy.attribute_keys)
            );
        }
        assert!(inventory_type_policy("dcim.not-a-type").is_none());
        assert!(inventory_type_attribute_keys("dcim.not-a-type").is_none());
    }

    /// Keys declared by the matrix are the projection's factual columns, not a
    /// reused union: a console-port template has no `bridge_id`, and a device has
    /// no `parent_id`.
    #[test]
    fn typed_projection_keys_are_type_specific() {
        assert_eq!(
            inventory_type_attribute_keys("dcim.consoleporttemplate"),
            Some(&["device_type_id", "module_type_id"][..])
        );
        assert_eq!(
            inventory_type_attribute_keys("dcim.interfacetemplate"),
            Some(&["device_type_id", "module_type_id", "bridge_id"][..])
        );
        assert_eq!(
            inventory_type_attribute_keys("dcim.poweroutlettemplate"),
            Some(&["device_type_id", "module_type_id", "power_port_id"][..])
        );
        assert_eq!(
            inventory_type_attribute_keys("dcim.inventoryitemtemplate"),
            Some(&["device_type_id", "manufacturer_id", "parent_id", "role_id"][..])
        );
        assert_eq!(
            inventory_type_attribute_keys("extras.tag"),
            Some(&["object_types"][..])
        );
        assert_eq!(
            inventory_type_attribute_keys("dcim.device"),
            Some(&["site_id", "role_id", "tenant_id", "status"][..])
        );
        assert_eq!(
            inventory_type_attribute_keys("ipam.prefix"),
            Some(&["tenant_id", "status"][..])
        );
        assert_eq!(
            inventory_type_attribute_keys("tenancy.tenant"),
            Some(&[] as &[&str])
        );
    }
}
