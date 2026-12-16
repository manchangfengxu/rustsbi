//! RPMI controller and service-group binding from the boot device tree.

use alloc::{format, string::String, sync::Arc, vec::Vec};
use runtime::{
    Error, Result,
    boot::{ColdbootHandoff, DeviceTreeView, FdtNode},
    memory::RegRange,
};

use super::{RpmiBus, shmem};
use crate::{
    board::Board,
    devicetree::{is_compatible, phandle, property_rows},
};

const MAILBOX_COMPATIBLE: &str = "riscv,rpmi-shmem-mbox";

pub(super) struct MailboxConfig {
    pub(super) slot_size: usize,
    pub(super) request: RegRange,
    pub(super) acknowledgement: RegRange,
    pub(super) platform_request: Option<RegRange>,
    pub(super) application_acknowledgement: Option<RegRange>,
    pub(super) doorbell: Option<(RegRange, u32)>,
}

pub(super) fn init(
    fdt: &DeviceTreeView<'_>,
    handoff: &mut ColdbootHandoff,
    board: &dyn Board,
) -> Result<Vec<Arc<RpmiBus>>> {
    let mut buses = Vec::new();
    fdt.try_for_each_enabled_node(|node, _, _| {
        if !is_compatible(node, &[MAILBOX_COMPATIBLE]) {
            return Ok(());
        }

        let policy = board.rpmi_controller_policy(node)?;
        if !policy.m_mode {
            return Ok(());
        }

        let controller = phandle(node).ok_or(Error::InvalidParam)?;
        let hidden_nodes = hidden_fdt_nodes(fdt, controller)?;
        let config = parse_mailbox(fdt, node)?;
        let discovered = shmem::init(config)?;
        for range in discovered.pmp_ranges.into_iter().flatten() {
            handoff.deny_pmp(range);
        }
        for path in hidden_nodes {
            handoff.hide_fdt_node(path);
        }

        let bus = Arc::new(RpmiBus {
            channel: discovered.channel,
            controller,
            fast_channel_notification: policy.fast_channel_notification,
            reported_resource_deny_alignment: policy.reported_resource_deny_alignment,
        });
        match bus.check_base() {
            Ok(()) => {
                info!(
                    "RPMI: M-mode endpoint initialized ({} response words)",
                    bus.response_words()
                );
                buses.push(bus);
            }
            Err(error) => warn!("RPMI: Base unavailable for {controller:#x}: {error:?}"),
        }
        Ok(())
    })?;
    Ok(buses)
}

fn parse_mailbox(fdt: &DeviceTreeView<'_>, node: FdtNode<'_, '_>) -> Result<MailboxConfig> {
    if crate::devicetree::u32_property(node, "#mbox-cells") != Some(1) {
        return Err(Error::InvalidParam);
    }
    let slot_size = usize::try_from(
        crate::devicetree::u32_property(node, "riscv,slot-size").ok_or(Error::InvalidParam)?,
    )
    .map_err(|_| Error::InvalidParam)?;
    let request = fdt
        .reg_by_name(node, "a2p-req")?
        .ok_or(Error::InvalidParam)?;
    let acknowledgement = fdt
        .reg_by_name(node, "p2a-ack")?
        .ok_or(Error::InvalidParam)?;
    let platform_request = fdt.reg_by_name(node, "p2a-req")?;
    let application_acknowledgement = fdt.reg_by_name(node, "a2p-ack")?;
    if platform_request.is_some() != application_acknowledgement.is_some() {
        return Err(Error::InvalidParam);
    }

    let doorbell = fdt.reg_by_name(node, "a2p-doorbell")?.map(|registers| {
        (
            registers,
            crate::devicetree::u32_property(node, "riscv,a2p-doorbell-value").unwrap_or(1),
        )
    });

    Ok(MailboxConfig {
        slot_size,
        request,
        acknowledgement,
        platform_request,
        application_acknowledgement,
        doorbell,
    })
}

pub(super) fn find_service_node<'view, 'tree>(
    fdt: &'view DeviceTreeView<'tree>,
    compatible: &str,
    controller: u32,
    group: u16,
) -> Result<Option<FdtNode<'view, 'tree>>> {
    let mut found = None;
    fdt.try_for_each_enabled_node(|node, _, _| {
        if !is_compatible(node, &[compatible]) {
            return Ok(());
        }
        let property = node.property("mboxes").ok_or(Error::InvalidParam)?;
        let mut rows = property_rows::<2>(property.value).ok_or(Error::InvalidParam)?;
        match (rows.next(), rows.next()) {
            (Some([provider, service_group]), None)
                if provider == controller && service_group == u32::from(group) =>
            {
                if found.replace(node).is_some() {
                    return Err(Error::InvalidParam);
                }
            }
            (Some(_), None) => {}
            _ => return Err(Error::InvalidParam),
        }
        Ok(())
    })?;
    Ok(found)
}

fn hidden_fdt_nodes(fdt: &DeviceTreeView<'_>, controller: u32) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    fdt.try_for_each_enabled_node(|node, _, path| {
        let references_controller = node
            .property("mboxes")
            .and_then(|property| property.value.get(..4))
            .and_then(|first| <[u8; 4]>::try_from(first).ok())
            .is_some_and(|first| u32::from_be_bytes(first) == controller);
        if phandle(node) == Some(controller) || references_controller {
            paths.push(format!("/{}", path[1..].join("/")));
        }
        Ok(())
    })?;
    Ok(paths)
}
