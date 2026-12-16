//! Board abstraction, selection, and publication across coldboot and warmboot.

pub(crate) mod allwinner_v821;
mod allwinner_v861;
mod qemu_virt;
mod sophgo_sg2042;
mod spacemit_k1;
mod spacemit_k3;

use alloc::boxed::Box;
use runtime::{
    Error, Result,
    boot::{ColdbootHandoff, DeviceTreeView, FdtNode},
    soc::{
        Soc,
        allwinner::{AllwinnerV821Soc, AllwinnerV861Soc},
        sophgo::SophgoSg2042Soc,
        spacemit::SpacemitK1Soc,
    },
    sync::Once,
};

/// Boot stage passed to [`Board::early_init`].
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum BootStage {
    /// Initial boot hart before core devices are initialized.
    Cold,
    /// Secondary or hardware-reset hart entering warmboot.
    Warm,
}

/// Board-initialized hardware handles consumed by vendor SBI extensions.
pub(crate) enum VendorDevices {
    /// Allwinner V821 Andes cache maintenance and optional USB DMA bypass hardware.
    AllwinnerV821(allwinner_v821::Devices),
}

/// Notification behavior for service fast-channels on one RPMI controller.
#[derive(Clone, Copy, Default)]
pub(crate) enum RpmiFastChannelNotification {
    /// Fast-channel updates do not ring a doorbell.
    #[default]
    None,
    /// Fast-channel updates reuse the RPMI transport's request doorbell.
    TransportDoorbell,
}

/// Platform policy for a firmware-discovered RPMI controller.
#[derive(Clone, Copy)]
pub(crate) struct RpmiControllerPolicy {
    /// Whether the controller belongs to the M-mode endpoint managed by RustSBI.
    pub(crate) m_mode: bool,
    /// How service fast-channels notify the controller when they have no dedicated doorbell.
    pub(crate) fast_channel_notification: RpmiFastChannelNotification,
    /// Platform-approved alignment for S/U-mode protection of reported RPMI resources.
    pub(crate) reported_resource_deny_alignment: usize,
}

impl Default for RpmiControllerPolicy {
    fn default() -> Self {
        Self {
            m_mode: true,
            fast_channel_notification: RpmiFastChannelNotification::None,
            reported_resource_deny_alignment: 4,
        }
    }
}

/// Board-specific startup operations performed across coldboot and warmboot.
pub(crate) trait Board: Send + Sync {
    /// Runs before core devices on coldboot and on every warmboot hart.
    fn early_init(&self, _stage: BootStage) -> Result<()> {
        Ok(())
    }

    /// Runs once on coldboot after core devices are ready and before SBI publication.
    fn init(
        &self,
        _fdt: &DeviceTreeView<'_>,
        _handoff: &mut ColdbootHandoff,
    ) -> Result<Option<VendorDevices>> {
        Ok(None)
    }

    /// Returns the privilege ownership and notification policy for an RPMI controller node.
    fn rpmi_controller_policy(&self, _node: FdtNode<'_, '_>) -> Result<RpmiControllerPolicy> {
        Ok(RpmiControllerPolicy::default())
    }
}

/// Default board with no platform-specific startup overrides.
struct Generic;

impl Board for Generic {}

static BOARD: Once<Box<dyn Board>> = Once::new();

/// Selects and publishes the concrete board once during coldboot.
pub(crate) fn init(fdt: &DeviceTreeView<'_>) -> Result<&'static dyn Board> {
    let board = select(fdt)?;
    Ok(BOARD.init(board)?.as_ref())
}

/// Returns the published board for warmboot initialization.
pub(crate) fn current() -> Result<&'static dyn Board> {
    BOARD.get().map(Box::as_ref).ok_or(Error::InvalidState)
}

fn select(fdt: &DeviceTreeView<'_>) -> Result<Box<dyn Board>> {
    if let Some(soc) = AllwinnerV821Soc::detect(fdt)? {
        return Ok(Box::new(allwinner_v821::AllwinnerV821::new(soc)));
    }
    if let Some(soc) = AllwinnerV861Soc::detect(fdt)? {
        return Ok(Box::new(allwinner_v861::AllwinnerV861::new(soc)));
    }
    if let Some(soc) = SpacemitK1Soc::detect(fdt)? {
        return Ok(Box::new(spacemit_k1::SpacemitK1::new(soc)));
    }
    if let Some(soc) = runtime::soc::spacemit::SpacemitK3Soc::detect(fdt)? {
        return Ok(Box::new(spacemit_k3::SpacemitK3(soc)));
    }
    if let Some(soc) = SophgoSg2042Soc::detect(fdt)? {
        return Ok(Box::new(sophgo_sg2042::SophgoSg2042::new(soc)));
    }
    if qemu_virt::detect(fdt) {
        return Ok(Box::new(qemu_virt::QemuVirt));
    }
    Ok(Box::new(Generic))
}
