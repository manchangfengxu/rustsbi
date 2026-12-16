//! RPMI CPPC service-group client and fast-channel backend.

use alloc::vec;
use rpmi::{
    cppc::{
        self,
        fast_channel::{self, FastChannelMode},
    },
    service_group,
};
use runtime::{
    Error, Result,
    boot::{DeviceTreeView, ReportedResources},
    hart::{HartId, PerHart},
    memory::{MmioRegion, PhysAddr, PhysAddrRange, Shmem, io_barrier},
};
use sbi_spec::cppc::register;

use super::CppcBackend;
use crate::{
    board::RpmiFastChannelNotification,
    driver::rpmi::{RpmiBus, RpmiGroup, version_major},
};

const CPPC_COMPATIBLE: &str = "riscv,rpmi-cppc";

pub(super) struct RpmiCppc {
    group: RpmiGroup,
    harts: PerHart<Option<ManagedHart>>,
    fast: Option<FastChannel>,
}

struct ManagedHart {
    id: u32,
    request_offset: usize,
    fast_widths: [Option<u32>; 2],
}

struct FastChannel {
    window: Shmem,
    notify: FastChannelNotify,
    mode: FastChannelMode,
}

enum FastChannelNotify {
    None,
    Transport,
    Doorbell {
        registers: MmioRegion,
        value: DoorbellValue,
    },
}

#[derive(Clone, Copy)]
enum DoorbellValue {
    U8(u8),
    U16(u16),
    U32(u32),
}

struct FastChannelDoorbell {
    range: PhysAddrRange,
    value: DoorbellValue,
}

struct FastChannelConfig {
    mode: FastChannelMode,
    region: PhysAddrRange,
    doorbell: Option<FastChannelDoorbell>,
}

impl FastChannelConfig {
    fn parse(data: &[u32]) -> Result<Self> {
        let &[
            flags,
            base_lo,
            base_hi,
            size_lo,
            size_hi,
            bell_lo,
            bell_hi,
            bell_value,
        ] = data
        else {
            return Err(Error::Io);
        };
        let mode = match flags & fast_channel::FAST_CHANNEL_MODE_MASK {
            mode if mode == FastChannelMode::Normal as u32 => FastChannelMode::Normal,
            mode if mode == FastChannelMode::Autonomous as u32 => FastChannelMode::Autonomous,
            _ => return Err(Error::InvalidParam),
        };
        let doorbell = if flags & fast_channel::DOORBELL_SUPPORTED != 0 {
            let address = join_u64(bell_lo, bell_hi);
            let value = match flags & fast_channel::DOORBELL_WIDTH_MASK {
                fast_channel::DOORBELL_WIDTH_8 => DoorbellValue::U8(bell_value as u8),
                fast_channel::DOORBELL_WIDTH_16 => DoorbellValue::U16(bell_value as u16),
                fast_channel::DOORBELL_WIDTH_32 => DoorbellValue::U32(bell_value),
                _ => return Err(Error::InvalidParam),
            };
            if !address.is_multiple_of(value.width() as u64) {
                return Err(Error::InvalidAddress);
            }
            let range = PhysAddrRange::from_start_len(PhysAddr::try_from(address)?, value.width())?;
            Some(FastChannelDoorbell { range, value })
        } else {
            None
        };

        let base = join_u64(base_lo, base_hi);
        let size =
            usize::try_from(join_u64(size_lo, size_hi)).map_err(|_| Error::InvalidAddress)?;
        if !base.is_multiple_of(fast_channel::REGION_ALIGNMENT as u64)
            || size < fast_channel::PERFORMANCE_REQUEST_SIZE
            || !size.is_multiple_of(4)
        {
            return Err(Error::InvalidParam);
        }
        let region = PhysAddrRange::from_start_len(PhysAddr::try_from(base)?, size)?;
        Ok(Self {
            mode,
            region,
            doorbell,
        })
    }
}

impl DoorbellValue {
    const fn width(self) -> usize {
        match self {
            Self::U8(_) => 1,
            Self::U16(_) => 2,
            Self::U32(_) => 4,
        }
    }
}

impl FastChannelNotify {
    fn notify(&self, group: &RpmiGroup) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Transport => group.notify(),
            Self::Doorbell { registers, value } => match value {
                DoorbellValue::U8(value) => registers.write(0, *value),
                DoorbellValue::U16(value) => registers.write(0, value.to_le()),
                DoorbellValue::U32(value) => registers.write(0, value.to_le()),
            },
        }
    }
}

impl RpmiCppc {
    /// Discovers RPMI CPPC support and initializes its optional fast-channel.
    pub(super) fn init(
        fdt: &DeviceTreeView<'_>,
        resources: &mut ReportedResources<'_>,
        bus: alloc::sync::Arc<RpmiBus>,
    ) -> Result<Option<Self>> {
        let Some(group) = bus.bind_group(fdt, CPPC_COMPATIBLE, cppc::SERVICE_GROUP_ID)? else {
            return Ok(None);
        };
        if version_major(group.version()) != service_group::STANDARD_VERSION_MAJOR {
            return Err(Error::NotSupported);
        }
        let mut harts = PerHart::new(|_| None);
        Self::discover_harts(&group, &mut harts)?;
        let fast = Self::discover_fast_channel(&group, &mut harts, resources)?;
        info!(
            "CPPC: RPMI backend initialized for {} harts (fast-channel: {})",
            HartId::all()
                .filter(|hart| harts.get(*hart).is_some())
                .count(),
            fast.is_some()
        );
        Ok(Some(Self { group, harts, fast }))
    }

    fn target(&self, hart: HartId) -> Result<&ManagedHart> {
        self.harts.get(hart).as_ref().ok_or(Error::NotSupported)
    }

    fn probe_register(group: &RpmiGroup, hart_id: u32, reg_id: u32) -> Result<Option<u32>> {
        let mut reply = [0u32; 2];
        match Self::cppc(group, cppc::PROBE_REG, &[reg_id, hart_id], &mut reply) {
            Ok([0]) => Ok(None),
            Ok([width]) => Ok(Some(*width)),
            Ok(_) => Err(Error::Io),
            Err(Error::NotSupported) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl CppcBackend for RpmiCppc {
    fn probe(&self, hart: HartId, reg_id: u32) -> Result<Option<u32>> {
        let Ok(target) = self.target(hart) else {
            return Ok(None);
        };
        if let Some((slot, _)) = self
            .fast
            .as_ref()
            .and_then(|fast| fast.register_slot(reg_id))
        {
            return Ok(target.fast_widths[slot]);
        }
        Self::probe_register(&self.group, target.id, reg_id)
    }

    fn read(&self, hart: HartId, reg_id: u32) -> Result<u64> {
        let target = self.target(hart)?;
        let mut reply = [0u32; 3];
        match Self::cppc(
            &self.group,
            cppc::READ_REG,
            &[reg_id, target.id],
            &mut reply,
        )? {
            &[lo, hi] => Ok(join_u64(lo, hi)),
            _ => Err(Error::Io),
        }
    }

    fn write(&self, hart: HartId, reg_id: u32, value: u64) -> Result<()> {
        let target = self.target(hart)?;
        if let Some(fast) = &self.fast
            && let Some((slot, offset)) = fast.register_slot(reg_id)
        {
            match target.fast_widths[slot] {
                None => return Err(Error::NotSupported),
                Some(32) => {}
                Some(_) => return Err(Error::Io),
            }
            fast.write(target.request_offset, offset, value as u32)?;
            io_barrier();
            fast.notify.notify(&self.group)?;
            return Ok(());
        }
        let mut reply = [0u32; 1];
        match Self::cppc(
            &self.group,
            cppc::WRITE_REG,
            &[reg_id, target.id, value as u32, (value >> 32) as u32],
            &mut reply,
        )? {
            [] => Ok(()),
            _ => Err(Error::Io),
        }
    }
}

impl FastChannel {
    fn register_slot(&self, reg_id: u32) -> Option<(usize, usize)> {
        match (self.mode, reg_id) {
            (FastChannelMode::Normal, register::DESIRED_PERFORMANCE) => {
                Some((0, fast_channel::PERFORMANCE_REQUEST_DESIRED_OFFSET))
            }
            (FastChannelMode::Autonomous, register::MIN_PERFORMANCE) => {
                Some((0, fast_channel::AUTONOMOUS_REQUEST_MINIMUM_OFFSET))
            }
            (FastChannelMode::Autonomous, register::MAX_PERFORMANCE) => {
                Some((1, fast_channel::AUTONOMOUS_REQUEST_MAXIMUM_OFFSET))
            }
            _ => None,
        }
    }

    fn write(&self, entry: usize, offset: usize, value: u32) -> Result<()> {
        if self.mode == FastChannelMode::Normal {
            self.window.write_u32(
                entry + fast_channel::PERFORMANCE_REQUEST_RESERVED_OFFSET,
                0u32,
            )?;
        }
        self.window.write_u32(entry + offset, value.to_le())
    }
}

impl RpmiCppc {
    // Reads the paginated RPMI hart list and maps each ID to a Runtime hart slot.
    fn discover_harts(group: &RpmiGroup, harts: &mut PerHart<Option<ManagedHart>>) -> Result<()> {
        let mut response = vec![0u32; group.response_words()];
        let mut start = 0u32;
        loop {
            let data = Self::cppc(group, cppc::GET_HART_LIST, &[start], &mut response)?;
            let page = HartListPage::from_data(data).ok_or(Error::Io)?;
            let returned = u32::try_from(page.ids.len()).map_err(|_| Error::Io)?;
            start = start.checked_add(returned).ok_or(Error::Io)?;
            for &raw in page.ids {
                let hart = match HartId::from_raw(usize::try_from(raw).map_err(|_| Error::Io)?) {
                    Ok(hart) => hart,
                    Err(Error::InvalidParam) => continue,
                    Err(error) => return Err(error),
                };
                *harts.get_mut(hart) = Some(ManagedHart {
                    id: raw,
                    request_offset: 0,
                    fast_widths: [None; 2],
                });
            }
            if page.remaining == 0 {
                break;
            }
        }
        if HartId::all().all(|hart| harts.get(hart).is_none()) {
            return Err(Error::NotSupported);
        }
        Ok(())
    }

    // Queries the RPMI fast-channel layout, caches target register widths, and acquires windows.
    fn discover_fast_channel(
        group: &RpmiGroup,
        harts: &mut PerHart<Option<ManagedHart>>,
        resources: &mut ReportedResources<'_>,
    ) -> Result<Option<FastChannel>> {
        let mut region_reply = [0u32; 9];
        let data = match Self::cppc(group, cppc::GET_FAST_CHANNEL_REGION, &[], &mut region_reply) {
            Ok(data) => data,
            Err(Error::NotSupported) => return Ok(None),
            Err(error) => return Err(error),
        };
        let config = FastChannelConfig::parse(data)?;
        Self::bind_fast_channel_harts(group, harts, config.mode, config.region.size())?;

        let notify = match config.doorbell {
            Some(doorbell) => FastChannelNotify::Doorbell {
                registers: resources
                    .acquire_mmio(doorbell.range, group.reported_resource_deny_alignment())?,
                value: doorbell.value,
            },
            None => match group.fast_channel_notification() {
                RpmiFastChannelNotification::None => FastChannelNotify::None,
                RpmiFastChannelNotification::TransportDoorbell => FastChannelNotify::Transport,
            },
        };
        let window =
            resources.acquire_shmem(config.region, group.reported_resource_deny_alignment())?;
        Ok(Some(FastChannel {
            window,
            notify,
            mode: config.mode,
        }))
    }

    fn bind_fast_channel_harts(
        group: &RpmiGroup,
        harts: &mut PerHart<Option<ManagedHart>>,
        mode: FastChannelMode,
        region_size: usize,
    ) -> Result<()> {
        let mut offset_reply = [0u32; 5];
        for hart in HartId::all() {
            let Some(target) = harts.get_mut(hart).as_mut() else {
                continue;
            };
            let fields = Self::cppc(
                group,
                cppc::GET_FAST_CHANNEL_OFFSET,
                &[target.id],
                &mut offset_reply,
            )?;
            let &[request_lo, request_hi, _, _] = fields else {
                return Err(Error::Io);
            };
            let offset = usize::try_from(join_u64(request_lo, request_hi))
                .map_err(|_| Error::InvalidAddress)?;
            if !offset.is_multiple_of(fast_channel::FAST_CHANNEL_ENTRY_ALIGNMENT) {
                return Err(Error::InvalidParam);
            }
            if offset > region_size - fast_channel::PERFORMANCE_REQUEST_SIZE {
                return Err(Error::BadRange);
            }
            target.request_offset = offset;
            target.fast_widths = match mode {
                FastChannelMode::Normal => [
                    Self::probe_register(group, target.id, register::DESIRED_PERFORMANCE)?,
                    None,
                ],
                FastChannelMode::Autonomous => [
                    Self::probe_register(group, target.id, register::MIN_PERFORMANCE)?,
                    Self::probe_register(group, target.id, register::MAX_PERFORMANCE)?,
                ],
            };
        }
        Ok(())
    }

    fn cppc<'a>(
        group: &RpmiGroup,
        service: u8,
        request: &[u32],
        response: &'a mut [u32],
    ) -> Result<&'a [u32]> {
        group.exchange_data(service, request, response)
    }
}

struct HartListPage<'a> {
    remaining: u32,
    ids: &'a [u32],
}

impl<'a> HartListPage<'a> {
    fn from_data(data: &'a [u32]) -> Option<Self> {
        let [remaining, returned, ids @ ..] = data else {
            return None;
        };
        if usize::try_from(*returned).ok()? != ids.len() || (*remaining != 0 && *returned == 0) {
            return None;
        }
        Some(Self {
            remaining: *remaining,
            ids,
        })
    }
}

fn join_u64(low: u32, high: u32) -> u64 {
    u64::from(low) | (u64::from(high) << 32)
}
