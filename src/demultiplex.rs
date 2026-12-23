//! Main types implementing the demultiplexer state-machine.
//!
//! Construct an instance of [`Demultiplex`](struct.Demultiplex.html) and feed it one a succession
//! of byte-slices containing the Transport Stream data.
//!
//! Users of this crate are expected to provide their own implementations of,
//!
//!  - [`PacketFilter`](trait.PacketFilter.html) - for defining per-stream-type handling, possibly
//!    by using the [`packet_filter_switch!()`](../macro.packet_filter_switch.html) macro to create
//!    an enum implementing this trait.
//!  - [`DemuxContext`](trait.DemuxContext.html) - to create specific `PacketFilter` instances
//!    for each type of sub-stream found within the Transport Stream data. possibly by using the
//!    [`demux_context!()`](../macro.demux_context.html) macro.

use crate::error::{DemuxError, ErrorSink};
use crate::packet;
use crate::psi;
use crate::psi::pat;
use crate::psi::pmt::PmtSection;
use crate::psi::pmt::StreamInfo;
use crate::psi::tsdt::TsdtSection;
use crate::StreamType;
use std::marker;

/// Trait to which `Demultiplex` delegates handling of subsets of Transport Stream packets.
///
/// A packet filter can collaborate with the owning `Demultiplex` instance via the `DemuxContext`
/// to which they will both be lent mutable access.  For example, by making entries in the
/// `FilterChangeset` owned by the `DemuxContext`, a `PacketFilter` implementation may alter
/// the handling of subsequent packets in the Transport Stream.
pub trait PacketFilter {
    /// The type of context-object used by the `Demultiplex` instance with which implementing
    /// `PacketFilters` will be collaborating.
    type Ctx: DemuxContext;

    /// Implements filter-specific packet processing logic.
    fn consume(&mut self, ctx: &mut Self::Ctx, pk: &packet::Packet<'_>);
}

/// No-op implementation of `PacketFilter`.
///
/// Sometimes a Transport Stream will contain packets that you know you want to ignore.  This type
/// can be used when you have to register a filter for such packets with the demultiplexer.
pub struct NullPacketFilter<Ctx: DemuxContext> {
    phantom: marker::PhantomData<Ctx>,
}
impl<Ctx: DemuxContext> Default for NullPacketFilter<Ctx> {
    fn default() -> NullPacketFilter<Ctx> {
        NullPacketFilter {
            phantom: marker::PhantomData,
        }
    }
}
impl<Ctx: DemuxContext> PacketFilter for NullPacketFilter<Ctx> {
    type Ctx = Ctx;
    fn consume(&mut self, _ctx: &mut Self::Ctx, _pk: &packet::Packet<'_>) {
        // ignore
    }
}

/// Creates the boilerplate needed for a filter-implementation-specific `DemuxContext`.
///
/// This macro takes two arguments; the name for the new type, and the name of an existing
/// implementation of `PacketFilter`.  It then..
///
/// 1. creates a struct with the given name, wrapping an instance of `FilterChangeset`
/// 2. provides an implementation of `default()` for that struct
/// 3. provides an implementation of `DemuxContext`
///
/// **NB** The implementation of `DemuxContext` will assume that your own implementation of the
/// type will provide a `do_construct()` method, to which its implementation of
/// [`DemuxContext::construct()`](DemuxContext::construct) will delegate.
///
/// # Example
///
/// ```
/// # #[macro_use]
/// # extern crate mpeg2ts_reader;
/// use mpeg2ts_reader::demultiplex;
/// # fn main() {
/// // Create an enum that implements PacketFilter as required by your application.
/// packet_filter_switch!{
///     MyFilterSwitch<MyDemuxContext> {
///         Pat: demultiplex::PatPacketFilter<MyDemuxContext>,
///         Pmt: demultiplex::PmtPacketFilter<MyDemuxContext>,
///         Nul: demultiplex::NullPacketFilter<MyDemuxContext>,
///     }
/// };
///
/// // Create an implementation of the DemuxContext trait for the PacketFilter implementation
/// // created above.
/// demux_context!(MyDemuxContext, MyFilterSwitch);
/// impl MyDemuxContext {
///     fn do_construct(&mut self, req: demultiplex::FilterRequest<'_, '_>) -> MyFilterSwitch {
///         // ...inspect 'req', construct appropriate 'MyFilterSwitch' variant
/// #        unimplemented!()
///     }
/// }
///
/// let mut ctx = MyDemuxContext::new();
/// // .. use the ctx value while demultiplexing some data ..
/// # }
/// ```
#[macro_export]
macro_rules! demux_context {
    ($name:ident, $filter:ty) => {
        pub struct $name {
            changeset: $crate::demultiplex::FilterChangeset<$filter>,
        }
        impl $name {
            pub fn new() -> Self {
                $name {
                    changeset: $crate::demultiplex::FilterChangeset::default(),
                }
            }
        }
        impl $crate::error::ErrorSink for $name {}
        impl $crate::demultiplex::DemuxContext for $name {
            type F = $filter;

            fn filter_changeset(&mut self) -> &mut $crate::demultiplex::FilterChangeset<Self::F> {
                &mut self.changeset
            }
            fn construct(&mut self, req: $crate::demultiplex::FilterRequest<'_, '_>) -> Self::F {
                self.do_construct(req)
            }
        }
    };
}

/// Creates an enum which implements [`PacketFilter`](demultiplex/trait.PacketFilter.html) by
/// delegating to other `PacketFilter` implementations, depending on the enum-variant.  It's
/// intended that the types created by this macro be used as the type-parameter for an instance of
/// the `Demultiplex` type, allowing `Demultiplex` to support many kinds of `PacketFilter`, without
/// the cost of having to box them.
///
/// See [demux_context!()](macro.demux_context.html) for an example.
#[macro_export]
macro_rules! packet_filter_switch {
    (
        $name:ident<$ctx:ty> {
            $( $case_name:ident : $t:ty ),*,
        }
    ) => {
        pub enum $name {
            $( $case_name($t), )*
        }
        impl $crate::demultiplex::PacketFilter for $name {
            type Ctx = $ctx;
            #[inline(always)]
            fn consume(&mut self, ctx: &mut $ctx, pk: &$crate::packet::Packet<'_>) {
                match self {
                    $( &mut $name::$case_name(ref mut f) => f.consume(ctx, pk), )*

                }
            }
        }
    }
}

/// Growable list of filters (implementations of [`PacketFilter`](trait.PacketFilter.html)),
/// indexed by [`Pid`](../packet/struct.Pid.html).  Lookups produce an `Option`, and the result
/// is `None` rather than `panic!()` when not found.
struct Filters<F: PacketFilter> {
    // We use a Vec keyed by PID rather than a HashMap, even though this may use more memory,
    // because looking up entries is in the hot path, and we want this to be as fast as possible.
    // The max size of this Vec is 2^13 = 8192 entries; the Pid type upholds this invariant
    // (will panic if trying to construct a value which is too large).
    filters_by_pid: Vec<Option<F>>,
}
impl<F: PacketFilter> Default for Filters<F> {
    fn default() -> Filters<F> {
        Filters {
            filters_by_pid: vec![],
        }
    }
}
impl<F: PacketFilter> Filters<F> {
    #[inline]
    pub fn contains(&self, pid: packet::Pid) -> bool {
        usize::from(pid) < self.filters_by_pid.len()
            && self.filters_by_pid[usize::from(pid)].is_some()
    }

    #[inline]
    pub fn get(&mut self, pid: packet::Pid) -> Option<&mut F> {
        if usize::from(pid) >= self.filters_by_pid.len() {
            None
        } else {
            self.filters_by_pid[usize::from(pid)].as_mut()
        }
    }

    pub fn insert(&mut self, pid: packet::Pid, filter: F) {
        let index = usize::from(pid);
        if index >= self.filters_by_pid.len() {
            self.filters_by_pid.resize_with(index + 1, || None);
        }
        self.filters_by_pid[index] = Some(filter);
    }

    pub fn remove(&mut self, pid: packet::Pid) {
        if usize::from(pid) < self.filters_by_pid.len() {
            self.filters_by_pid[usize::from(pid)] = None;
        }
    }
}

// A filter can't change the map of filters-by-pid that it is itself owned by while the filter is
// running, so this changeset protocol allows a filter to specify any filter updates required so
// the demultiplexer can apply them when the filter is complete

/// Represents the intention to either insert a new `PacketFilter` into the `Demultiplex` instance
/// or remove an old `PacketFilter` from the `Demultiplex` instance.
pub enum FilterChange<F: PacketFilter> {
    /// Insert the given filter for the given `Pid`.
    Insert(packet::Pid, F),
    /// Remove any filter for the given `Pid`.
    Remove(packet::Pid),
}
impl<F: PacketFilter> FilterChange<F> {
    fn apply(self, filters: &mut Filters<F>) {
        match self {
            FilterChange::Insert(pid, filter) => filters.insert(pid, filter),
            FilterChange::Remove(pid) => filters.remove(pid),
        };
    }
}
impl<F: PacketFilter> std::fmt::Debug for FilterChange<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        match *self {
            FilterChange::Insert(pid, _) => write!(f, "FilterChange::Insert {{ {:?}, ... }}", pid),
            FilterChange::Remove(pid) => write!(f, "FilterChange::Remove {{ {:?}, ... }}", pid),
        }
    }
}

/// Owns a queue of [`FilterChange`](enum.FilterChange.html) objects representing pending updates
/// to the Pid handling of the `Demultiplexer`.
///
/// These changes need to be queued since practically a `PacketFilter` implementation cannot be
/// allowed to remove itself from the owning `Demultiplex` instance while it is in the act of
/// filtering a packet.
///
/// The public interface allows items to be added to the queue, and the internal implementation of
/// `Demultiplex` will later remove them.
#[derive(Debug)]
pub struct FilterChangeset<F: PacketFilter> {
    updates: Vec<FilterChange<F>>,
}
impl<F: PacketFilter> Default for FilterChangeset<F> {
    fn default() -> FilterChangeset<F> {
        FilterChangeset {
            updates: Vec::new(),
        }
    }
}
impl<F: PacketFilter> FilterChangeset<F> {
    /// Queue the insertion of the given `PacketFilter` for the given Pid, after the `Demultiplex`
    /// instance has finished handling the current packet.
    pub fn insert(&mut self, pid: packet::Pid, filter: F) {
        self.updates.push(FilterChange::Insert(pid, filter))
    }
    /// Queue the removal of the existing `PacketFilter` for the given Pid, after the `Demultiplex`
    /// instance has finished handling the current packet.
    pub fn remove(&mut self, pid: packet::Pid) {
        self.updates.push(FilterChange::Remove(pid))
    }

    fn apply(&mut self, filters: &mut Filters<F>) {
        for update in self.updates.drain(..) {
            update.apply(filters);
        }
    }
    /// Are there any changes queued in this changeset?
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty()
    }
}

impl<F: PacketFilter> std::iter::IntoIterator for FilterChangeset<F> {
    type Item = FilterChange<F>;
    type IntoIter = std::vec::IntoIter<FilterChange<F>>;

    fn into_iter(self) -> std::vec::IntoIter<FilterChange<F>> {
        self.updates.into_iter()
    }
}

/// Request that may be submitted to a
/// [`DemuxContext::construct()`](trait.DemuxContext.html) implementation.
#[derive(Debug)]
pub enum FilterRequest<'a, 'buf> {
    /// requests a filter implementation for handling a PID contained in the transport stream that
    /// was not announced via other means (PAT/PMT).
    ByPid(packet::Pid),
    /// requests a filter for the stream with the given details which has just been discovered
    /// within a Program Map Table section.
    ByStream {
        /// The `Pid` of the program containing the stream to be handled
        program_pid: packet::Pid,
        /// The type of the stream to be handled
        stream_type: StreamType,
        /// The full PmtSection defining the stream needing to he handled
        pmt: &'a PmtSection<'buf>,
        /// the PMT stream information for the specific stream being handled (which will be one
        /// of the values inside the `pmt` which is also provided.
        stream_info: &'a StreamInfo<'buf>,
    },
    /// Requests a filter implementation for handling Program Map Table sections
    Pmt {
        /// the `Pid` which contains the PMT
        pid: packet::Pid,
        /// the _program number_ of the program for which this will be the PMT
        program_number: u16,
    },
    /// requests a filter implementation to handle packets containing Network Information Table data
    Nit {
        /// The `Pid` of the packets which contain the NIT.
        pid: packet::Pid,
    },
}

struct PmtProcessor<Ctx: DemuxContext> {
    pid: packet::Pid,
    _program_number: u16,
    filters_registered: fixedbitset::FixedBitSet,
    phantom: marker::PhantomData<Ctx>,
}

impl<Ctx: DemuxContext> PmtProcessor<Ctx> {
    /// Per the spec, the maximum section_length for a PMT section is 1021.
    const SECTION_LENGTH_LIMIT: usize = 1021;

    pub fn new(pid: packet::Pid, program_number: u16) -> PmtProcessor<Ctx> {
        PmtProcessor {
            pid,
            _program_number: program_number,
            filters_registered: fixedbitset::FixedBitSet::with_capacity(packet::Pid::PID_COUNT),
            phantom: marker::PhantomData,
        }
    }

    fn new_table(
        &mut self,
        ctx: &mut Ctx,
        header: &psi::SectionCommonHeader,
        _table_syntax_header: &psi::TableSyntaxHeader<'_>,
        sect: &PmtSection<'_>,
    ) {
        if 0x02 != header.table_id {
            ctx.error(DemuxError::InvalidTableId {
                pid: self.pid,
                expected: 0x02,
                actual: header.table_id,
            });
            return;
        }
        // pass the table_id value this far!
        let mut pids_seen = fixedbitset::FixedBitSet::with_capacity(packet::Pid::PID_COUNT);
        for result in sect.streams() {
            let stream_info = match result {
                Ok(info) => info,
                Err(e) => {
                    ctx.error(DemuxError::PmtParseError {
                        pid: self.pid,
                        error: e,
                    });
                    continue;
                }
            };
            let pes_packet_consumer = ctx.construct(FilterRequest::ByStream {
                program_pid: self.pid,
                stream_type: stream_info.stream_type(),
                pmt: sect,
                stream_info: &stream_info,
            });
            ctx.filter_changeset()
                .insert(stream_info.elementary_pid(), pes_packet_consumer);
            pids_seen.insert(usize::from(stream_info.elementary_pid()));
            self.filters_registered
                .insert(usize::from(stream_info.elementary_pid()));
        }
        // remove filters for descriptors we've seen before that are not present in this updated
        // table,
        self.remove_outdated(ctx, pids_seen);
    }

    fn remove_outdated(&mut self, ctx: &mut Ctx, pids_seen: fixedbitset::FixedBitSet) {
        for pid in self.filters_registered.difference(&pids_seen) {
            ctx.filter_changeset().remove(packet::Pid::new(pid as u16));
        }
        self.filters_registered = pids_seen;
    }
}

impl<Ctx: DemuxContext> psi::WholeSectionSyntaxPayloadParser for PmtProcessor<Ctx> {
    type Context = Ctx;

    fn section(
        &mut self,
        ctx: &mut Self::Context,
        header: &psi::SectionCommonHeader,
        table_syntax_header: &psi::TableSyntaxHeader<'_>,
        data: &[u8],
    ) {
        if header.section_length > Self::SECTION_LENGTH_LIMIT {
            ctx.error(DemuxError::SectionTooLarge {
                pid: self.pid,
                table_id: header.table_id,
                length: header.section_length,
                limit: Self::SECTION_LENGTH_LIMIT,
            });
            return;
        }
        let start = psi::SectionCommonHeader::SIZE + psi::TableSyntaxHeader::SIZE;
        let end = data.len() - 4; // remove CRC bytes
        match PmtSection::from_bytes(&data[start..end]) {
            Ok(sect) => self.new_table(ctx, header, table_syntax_header, &sect),
            Err(e) => ctx.error(DemuxError::PmtParseError {
                pid: self.pid,
                error: e,
            }),
        }
    }
}

type PacketFilterConsumer<Proc> = psi::SectionSyntaxFramer<
    psi::DedupSectionSyntaxPayloadParser<psi::CrcCheckWholeSectionSyntaxPayloadParser<Proc>>,
>;

/// `PacketFilter` implementation which will insert some other `PacketFilter` into the `Demultiplex`
/// instance for each sub-stream listed in one of the stream's PMT-sections.
///
/// The particular `PacketFilter` to be inserted is determined by querying
/// [`DemuxContxt::construct()`](trait.DemuxContext.html), passing a
/// [`FilterRequest::ByStream`](enum.FilterRequest.html#variant.ByStream) request.
pub struct PmtPacketFilter<Ctx: DemuxContext + 'static> {
    pmt_section_packet_consumer: PacketFilterConsumer<PmtProcessor<Ctx>>,
}
impl<Ctx: DemuxContext> PmtPacketFilter<Ctx> {
    /// creates a new `PmtPacketFilter` for PMT sections in packets with the given `Pid`, and for
    /// the given _program number_.
    pub fn new(pid: packet::Pid, program_number: u16) -> PmtPacketFilter<Ctx> {
        let pmt_proc = PmtProcessor::new(pid, program_number);
        PmtPacketFilter {
            pmt_section_packet_consumer: psi::SectionSyntaxFramer::new(
                pid,
                psi::DedupSectionSyntaxPayloadParser::new(
                    psi::CrcCheckWholeSectionSyntaxPayloadParser::new(pid, pmt_proc),
                ),
            ),
        }
    }
}
impl<Ctx: DemuxContext> PacketFilter for PmtPacketFilter<Ctx> {
    type Ctx = Ctx;

    fn consume(&mut self, ctx: &mut Self::Ctx, pk: &packet::Packet<'_>) {
        self.pmt_section_packet_consumer.consume(ctx, pk);
    }
}

/// Trait for types that consume Transport Stream Description Table data.
///
/// Implement this trait to receive parsed TSDT sections.  The TSDT carries descriptors that
/// apply to the entire transport stream.
pub trait TsdtConsumer<Ctx> {
    /// Called when a complete TSDT section has been received.
    fn tsdt(
        &mut self,
        ctx: &mut Ctx,
        header: &psi::TableSyntaxHeader<'_>,
        section: &TsdtSection<'_>,
    );
}

struct TsdtProcessor<Ctx: DemuxContext, C: TsdtConsumer<Ctx>> {
    consumer: C,
    phantom: marker::PhantomData<Ctx>,
}

impl<Ctx: DemuxContext, C: TsdtConsumer<Ctx>> TsdtProcessor<Ctx, C> {
    /// Per the spec, the maximum section_length for a TSDT section is 1021.
    const SECTION_LENGTH_LIMIT: usize = 1021;

    fn new(consumer: C) -> TsdtProcessor<Ctx, C> {
        TsdtProcessor {
            consumer,
            phantom: marker::PhantomData,
        }
    }
}

impl<Ctx: DemuxContext, C: TsdtConsumer<Ctx>> psi::WholeSectionSyntaxPayloadParser
    for TsdtProcessor<Ctx, C>
{
    type Context = Ctx;

    fn section(
        &mut self,
        ctx: &mut Self::Context,
        header: &psi::SectionCommonHeader,
        table_syntax_header: &psi::TableSyntaxHeader<'_>,
        data: &[u8],
    ) {
        if header.table_id != 0x03 {
            ctx.error(DemuxError::InvalidTableId {
                pid: psi::tsdt::TSDT_PID,
                expected: 0x03,
                actual: header.table_id,
            });
            return;
        }
        if header.section_length > Self::SECTION_LENGTH_LIMIT {
            ctx.error(DemuxError::SectionTooLarge {
                pid: psi::tsdt::TSDT_PID,
                table_id: header.table_id,
                length: header.section_length,
                limit: Self::SECTION_LENGTH_LIMIT,
            });
            return;
        }
        let start = psi::SectionCommonHeader::SIZE + psi::TableSyntaxHeader::SIZE;
        let end = data.len() - 4; // remove CRC bytes
        let section = TsdtSection::new(&data[start..end]);
        self.consumer.tsdt(ctx, table_syntax_header, &section);
    }
}

/// `PacketFilter` implementation for handling Transport Stream Description Table sections.
///
/// Users create an instance by providing a [`TsdtConsumer`] implementation, and then register
/// this filter for [`TSDT_PID`](../psi/tsdt/constant.TSDT_PID.html) in their `do_construct()`
/// method.
pub struct TsdtPacketFilter<Ctx: DemuxContext + 'static, C: TsdtConsumer<Ctx>> {
    tsdt_section_packet_consumer: PacketFilterConsumer<TsdtProcessor<Ctx, C>>,
}
impl<Ctx: DemuxContext, C: TsdtConsumer<Ctx>> TsdtPacketFilter<Ctx, C> {
    /// Creates a new `TsdtPacketFilter` that delivers parsed TSDT sections to the given consumer.
    pub fn new(consumer: C) -> TsdtPacketFilter<Ctx, C> {
        let pid = psi::tsdt::TSDT_PID;
        let tsdt_proc = TsdtProcessor::new(consumer);
        TsdtPacketFilter {
            tsdt_section_packet_consumer: psi::SectionSyntaxFramer::new(
                pid,
                psi::DedupSectionSyntaxPayloadParser::new(
                    psi::CrcCheckWholeSectionSyntaxPayloadParser::new(pid, tsdt_proc),
                ),
            ),
        }
    }
}
impl<Ctx: DemuxContext, C: TsdtConsumer<Ctx>> PacketFilter for TsdtPacketFilter<Ctx, C> {
    type Ctx = Ctx;

    fn consume(&mut self, ctx: &mut Self::Ctx, pk: &packet::Packet<'_>) {
        self.tsdt_section_packet_consumer.consume(ctx, pk);
    }
}

struct PatProcessor<Ctx: DemuxContext> {
    filters_registered: fixedbitset::FixedBitSet, // TODO: https://crates.io/crates/typenum_bitset ?
    phantom: marker::PhantomData<Ctx>,
}

impl<Ctx: DemuxContext> Default for PatProcessor<Ctx> {
    fn default() -> PatProcessor<Ctx> {
        PatProcessor {
            filters_registered: fixedbitset::FixedBitSet::with_capacity(packet::Pid::PID_COUNT),
            phantom: marker::PhantomData,
        }
    }
}
impl<Ctx: DemuxContext> PatProcessor<Ctx> {
    /// Per the spec, the maximum section_length for a PAT section is 1021.
    const SECTION_LENGTH_LIMIT: usize = 1021;

    fn new_table(
        &mut self,
        ctx: &mut Ctx,
        header: &psi::SectionCommonHeader,
        _table_syntax_header: &psi::TableSyntaxHeader<'_>,
        sect: &pat::PatSection<'_>,
    ) {
        if 0x00 != header.table_id {
            ctx.error(DemuxError::InvalidTableId {
                pid: psi::pat::PAT_PID,
                expected: 0x00,
                actual: header.table_id,
            });
            return;
        }
        let mut pids_seen = fixedbitset::FixedBitSet::with_capacity(packet::Pid::PID_COUNT);
        // add or update filters for descriptors we've not seen before,
        for result in sect.programs() {
            let desc = match result {
                Ok(desc) => desc,
                Err(e) => {
                    ctx.error(DemuxError::PatEntryParseError { error: e });
                    continue;
                }
            };
            let filter = match desc {
                pat::ProgramDescriptor::Program {
                    program_number,
                    pid,
                } => ctx.construct(FilterRequest::Pmt {
                    pid,
                    program_number,
                }),
                pat::ProgramDescriptor::Network { pid } => {
                    ctx.construct(FilterRequest::Nit { pid })
                }
            };
            ctx.filter_changeset().insert(desc.pid(), filter);
            pids_seen.insert(usize::from(desc.pid()));
            self.filters_registered.insert(usize::from(desc.pid()));
        }
        // remove filters for descriptors we've seen before that are not present in this updated
        // table,
        self.remove_outdated(ctx, pids_seen);
    }

    fn remove_outdated(&mut self, ctx: &mut Ctx, pids_seen: fixedbitset::FixedBitSet) {
        for pid in self.filters_registered.difference(&pids_seen) {
            ctx.filter_changeset().remove(packet::Pid::new(pid as u16));
        }
        self.filters_registered = pids_seen;
    }
}

impl<Ctx: DemuxContext> psi::WholeSectionSyntaxPayloadParser for PatProcessor<Ctx> {
    type Context = Ctx;

    fn section(
        &mut self,
        ctx: &mut Self::Context,
        header: &psi::SectionCommonHeader,
        table_syntax_header: &psi::TableSyntaxHeader<'_>,
        data: &[u8],
    ) {
        if header.section_length > Self::SECTION_LENGTH_LIMIT {
            ctx.error(DemuxError::SectionTooLarge {
                pid: psi::pat::PAT_PID,
                table_id: header.table_id,
                length: header.section_length,
                limit: Self::SECTION_LENGTH_LIMIT,
            });
            return;
        }
        let start = psi::SectionCommonHeader::SIZE + psi::TableSyntaxHeader::SIZE;
        let end = data.len() - 4; // remove CRC bytes
        self.new_table(
            ctx,
            header,
            table_syntax_header,
            &pat::PatSection::new(&data[start..end]),
        );
    }
}

// ---- demux ----

/// Context shared between the `Dumultiplex` object and the `PacketFilter` instances
/// which customise its behaviour.
///
/// This trait defines behaviour that the process of demultiplexing requires from the context
/// object, but an application has the opportunity to add further state to the type implementing
/// this trait, if desired.
pub trait DemuxContext: Sized + ErrorSink {
    /// the type of `PacketFilter` which the `Demultiplex` object needs to use
    type F: PacketFilter<Ctx = Self>;

    /// mutable reference to the `FilterChangeset` this context holds
    fn filter_changeset(&mut self) -> &mut FilterChangeset<Self::F>;

    /// The application using this crate should provide an implementation of this method that
    /// returns an instance of `PacketFilter` implementing the application's desired handling for
    /// the given content.
    fn construct(&mut self, req: FilterRequest<'_, '_>) -> Self::F;
}

/// `PacketFilter` implementation which will insert some other `PacketFilter` into the `Demultiplex`
/// instance for each program listed in the stream's PAT-section.
///
/// The particular `PacketFilter` to be inserted is determined by querying
/// [`DemuxContext::construct()`](trait.DemuxContext.html), passing a
/// [`FilterRequest::Pmt`](enum.FilterRequest.html#variant.Pmt) request.
pub struct PatPacketFilter<Ctx: DemuxContext> {
    pat_section_packet_consumer: PacketFilterConsumer<PatProcessor<Ctx>>,
}
impl<Ctx: DemuxContext> Default for PatPacketFilter<Ctx> {
    fn default() -> PatPacketFilter<Ctx> {
        let pid = psi::pat::PAT_PID;
        let pat_proc = PatProcessor::default();
        PatPacketFilter {
            pat_section_packet_consumer: psi::SectionSyntaxFramer::new(
                pid,
                psi::DedupSectionSyntaxPayloadParser::new(
                    psi::CrcCheckWholeSectionSyntaxPayloadParser::new(pid, pat_proc),
                ),
            ),
        }
    }
}
impl<Ctx: DemuxContext> PacketFilter for PatPacketFilter<Ctx> {
    type Ctx = Ctx;

    fn consume(&mut self, ctx: &mut Self::Ctx, pk: &packet::Packet<'_>) {
        self.pat_section_packet_consumer.consume(ctx, pk);
    }
}

/// Transport Stream demultiplexer.
///
/// Uses the `DemuxContext` passed to `new()` to create Filters for
/// processing the payloads of each packet discovered in the TransportStream.
///
/// # Incremental parsing
///
/// Successive sections of transport stream data can be passed in order to `push()`, and the
/// demultiplexing process will resume at the start of one buffer where it left off at the end of
/// the last.  This supports for example the processing of sections of TS data as they are received
/// from the network, without needing to copy them out of the source network buffer.
pub struct Demultiplex<Ctx: DemuxContext> {
    processor_by_pid: Filters<Ctx::F>,
}
impl<Ctx: DemuxContext> Demultiplex<Ctx> {
    /// Create a `Dumultiplex` instance, and populate it with an initial `PacketFilter` for
    /// handling PAT packets (which is created by the given `DemuxContext` object).
    /// The returned value does not retain any reference to the given `DemuxContext` reference.
    pub fn new(ctx: &mut Ctx) -> Demultiplex<Ctx> {
        let mut result = Demultiplex {
            processor_by_pid: Filters::default(),
        };

        result.processor_by_pid.insert(
            psi::pat::PAT_PID,
            ctx.construct(FilterRequest::ByPid(psi::pat::PAT_PID)),
        );

        result
    }

    /// Parse the Transport Stream packets in the given buffer, using functions from the given
    /// `DemuxContent` object
    pub fn push(&mut self, ctx: &mut Ctx, buf: &[u8]) {
        // TODO: simplify
        let mut itr = buf
            .chunks_exact(packet::Packet::SIZE)
            .map(packet::Packet::try_new);
        let Some(Ok(mut pk)) = itr.next() else {
            return;
        };
        loop {
            let this_pid = pk.pid();

            if !self.processor_by_pid.contains(this_pid) {
                // If PAT/PMT have not yet caused a filter to be defined for a some PID, let the
                // given context have a chance to add a filter if it knows how.  If the PID is
                // simply not (yet) known, the context can always respond with NullPacketFilter,
                // to ignore packets with this PID.
                let filter = ctx.construct(FilterRequest::ByPid(this_pid));
                self.processor_by_pid.insert(this_pid, filter);
            }

            // Get filter and process consecutive packets with same PID
            let this_proc = self.processor_by_pid.get(this_pid).unwrap();

            loop {
                // Validate and process current packet
                if pk.transport_error_indicator() {
                    // drop packets that have transport_error_indicator set, on the assumption that
                    // the contents are nonsense
                    ctx.error(DemuxError::TransportError { pid: this_pid });
                } else if pk.transport_scrambling_control().is_scrambled() {
                    // TODO: allow descrambler to be plugged in
                    ctx.error(DemuxError::ScrambledPacket { pid: this_pid });
                } else {
                    this_proc.consume(ctx, &pk);

                    // If filter scheduled changes, apply them
                    if !ctx.filter_changeset().is_empty() {
                        ctx.filter_changeset().apply(&mut self.processor_by_pid);
                        debug_assert!(ctx.filter_changeset().is_empty());
                        // It's possible that filter_changeset could have changed the filter for
                        // the current PID, so break out of the inner loop in order to look the
                        // filter up afresh for the next packet
                        pk = if let Some(Ok(p)) = itr.next() {
                            p
                        } else {
                            return;
                        };
                        break;
                    }
                }
                pk = if let Some(Ok(p)) = itr.next() {
                    p
                } else {
                    return;
                };

                // If PID changed, break to get new filter reference
                if pk.pid() != this_pid {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test {
    use assert_matches::assert_matches;
    use bitstream_io::{BitWrite, BitWriter, BE};
    use hex_literal::*;
    use std::io;

    use crate::demultiplex;
    use crate::demultiplex::{Filters, NullPacketFilter, PacketFilter};
    use crate::packet;
    use crate::packet::{Packet, Pid};
    use crate::psi;
    use crate::psi::WholeSectionSyntaxPayloadParser;
    use bitstream_io::BigEndian;

    pub struct CountPacketFilter {
        count: u64,
    }
    impl PacketFilter for CountPacketFilter {
        type Ctx = NullDemuxContext;

        fn consume(&mut self, _ctx: &mut Self::Ctx, _pk: &Packet<'_>) {
            self.count += 1;
        }
    }

    packet_filter_switch! {
        NullFilterSwitch<NullDemuxContext> {
            Pat: demultiplex::PatPacketFilter<NullDemuxContext>,
            Pmt: demultiplex::PmtPacketFilter<NullDemuxContext>,
            Nul: demultiplex::NullPacketFilter<NullDemuxContext>,
            Count: CountPacketFilter,
        }
    }
    pub struct NullDemuxContext {
        pub changeset: demultiplex::FilterChangeset<NullFilterSwitch>,
        pub errors: Vec<crate::error::DemuxError>,
    }
    impl NullDemuxContext {
        pub fn new() -> Self {
            NullDemuxContext {
                changeset: demultiplex::FilterChangeset::default(),
                errors: Vec::new(),
            }
        }
    }
    impl crate::error::ErrorSink for NullDemuxContext {
        fn error(&mut self, error: crate::error::DemuxError) {
            self.errors.push(error);
        }
    }
    impl demultiplex::DemuxContext for NullDemuxContext {
        type F = NullFilterSwitch;

        fn filter_changeset(&mut self) -> &mut demultiplex::FilterChangeset<Self::F> {
            &mut self.changeset
        }
        fn construct(&mut self, req: demultiplex::FilterRequest<'_, '_>) -> Self::F {
            self.do_construct(req)
        }
    }
    impl NullDemuxContext {
        fn do_construct(&mut self, req: demultiplex::FilterRequest<'_, '_>) -> NullFilterSwitch {
            match req {
                demultiplex::FilterRequest::ByPid(psi::pat::PAT_PID) => {
                    NullFilterSwitch::Pat(demultiplex::PatPacketFilter::default())
                }
                demultiplex::FilterRequest::ByPid(_) => {
                    NullFilterSwitch::Nul(demultiplex::NullPacketFilter::default())
                }
                demultiplex::FilterRequest::ByStream { .. } => {
                    NullFilterSwitch::Nul(demultiplex::NullPacketFilter::default())
                }
                demultiplex::FilterRequest::Pmt {
                    pid,
                    program_number,
                } => NullFilterSwitch::Pmt(demultiplex::PmtPacketFilter::new(pid, program_number)),
                demultiplex::FilterRequest::Nit { .. } => {
                    NullFilterSwitch::Nul(demultiplex::NullPacketFilter::default())
                }
            }
        }
    }

    #[test]
    fn demux_empty() {
        let mut ctx = NullDemuxContext::new();
        let mut deplex = demultiplex::Demultiplex::new(&mut ctx);
        deplex.push(&mut ctx, &[0x0; 0][..]);
    }

    #[test]
    fn pat() {
        // this PAT data references a program with PID 480
        let buf = hex!("474000150000B00D0001C100000001E1E02D507804FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF");
        let mut ctx = NullDemuxContext::new();
        let mut deplex = demultiplex::Demultiplex::new(&mut ctx);
        deplex.push(&mut ctx, &buf[..]);
        // check that a processor was registered for the program referenced by the PAT
        assert!(deplex.processor_by_pid.contains(Pid::new(480)));
    }

    #[test]
    fn pat_no_existing_program() {
        let mut processor = demultiplex::PatProcessor::default();
        let section = [
            0, 0, 0, // common header
            // table syntax header
            0x0D, 0x00, 0b00000001, 0xC1, 0x00, // PAT section
            0, 1, // program_number
            0, 101, // pid
            0, 0, 0, 0, // CRC (incorrect!)
        ];
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        let mut changes = ctx.changeset.updates.into_iter();
        if let Some(demultiplex::FilterChange::Insert(pid, _)) = changes.next() {
            assert_eq!(packet::Pid::new(101), pid);
        } else {
            panic!();
        }
    }

    #[test]
    fn pat_remove_existing_program() {
        let mut ctx = NullDemuxContext::new();
        let mut processor = demultiplex::PatProcessor::default();
        {
            let section = [
                0, 0, 0, // common header
                // table syntax header
                0x0D, 0x00, 0b00000001, 0xC1, 0x00,
                // PAT with a single program; next version of the  table removes this,
                0, 1, // program_number
                0, 101, // pid
                0, 0, 0, 0, // CRC (incorrect)
            ];
            let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
            let table_syntax_header =
                psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
            processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        }
        ctx.changeset.updates.clear();
        {
            let section = [
                0, 0, 0, // common header
                // table syntax header
                0x0D, 0x00, 0b00000011, 0xC1, 0x00, // new version!
                // empty PMT - simulate removal of PID 101
                0, 0, 0, 0, // CRC (incorrect)
            ];
            let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
            let table_syntax_header =
                psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
            processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        }
        let mut changes = ctx.changeset.updates.into_iter();
        if let Some(demultiplex::FilterChange::Remove(pid)) = changes.next() {
            assert_eq!(packet::Pid::new(101), pid);
        } else {
            panic!();
        }
    }

    pub(crate) fn make_test_data<F>(builder: F) -> Vec<u8>
    where
        F: Fn(&mut BitWriter<Vec<u8>, BE>) -> Result<(), io::Error>,
    {
        let data: Vec<u8> = Vec::new();
        let mut w = BitWriter::endian(data, BigEndian);
        builder(&mut w).unwrap();
        w.into_writer()
    }

    #[test]
    fn pmt_new_stream() {
        // TODO arrange for the filter table to already contain an entry for PID 101
        let pid = packet::Pid::new(101);
        let program_number = 1001;
        let mut processor = demultiplex::PmtProcessor::new(pid, program_number);
        let section = make_test_data(|w| {
            // common section header,
            w.write::<8, u32>(0x02)?; // table_id
            w.write_bit(true)?; // section_syntax_indicator
            w.write_bit(false)?; // private_indicator
            w.write::<2, u32>(3)?; // reserved
            w.write::<12, u32>(20)?; // section_length

            // section syntax header,
            w.write::<16, u32>(0)?; // id
            w.write::<2, u32>(3)?; // reserved
            w.write::<5, u32>(0)?; // version
            w.write::<1, u32>(1)?; // current_next_indicator
            w.write::<8, u32>(0)?; // section_number
            w.write::<8, u32>(0)?; // last_section_number

            // PMT section payload
            w.write::<3, u32>(7)?; // reserved
            w.write::<13, u32>(123)?; // pcr_pid
            w.write::<4, u32>(15)?; // reserved
            w.write::<12, u32>(0)?; // program_info_length

            // program_info_length=0, so no descriptors follow; straight into stream info
            w.write::<8, u32>(0)?; // stream_type
            w.write::<3, u32>(7)?; // reserved
            w.write::<13, u32>(201)?; // elementary_pid
            w.write::<4, u32>(15)?; // reserved
            w.write::<12, u32>(6)?; // es_info_length

            // and now, two made-up descriptors which need to fill up es_info_length-bytes
            w.write::<8, u32>(0)?; // descriptor_tag
            w.write::<8, u32>(1)?; // descriptor_length
            w.write::<8, u32>(0)?; // made-up descriptor data not following any spec

            // second descriptor
            w.write::<8, u32>(0)?; // descriptor_tag
            w.write::<8, u32>(1)?; // descriptor_length
            w.write::<8, u32>(0)?; // made-up descriptor data not following any spec
            w.write::<32, u32>(0) // CRC (incorrect)
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        let mut changes = ctx.changeset.updates.into_iter();
        if let Some(demultiplex::FilterChange::Insert(pid, _)) = changes.next() {
            assert_eq!(packet::Pid::new(201), pid);
        } else {
            panic!();
        }
    }

    // ---- PAT error path tests ----

    #[test]
    fn pat_invalid_table_id() {
        let mut processor = demultiplex::PatProcessor::default();
        let section = [
            0xFF, 0, 0, // common header with wrong table_id
            0x0D, 0x00, 0b00000001, 0xC1, 0x00, // table syntax header
            0, 0, 0, 0, // CRC
        ];
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(ctx.changeset.updates.is_empty());
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::InvalidTableId { actual: 0xFF, .. }]
        );
    }

    #[test]
    fn pat_section_too_large() {
        let mut processor = demultiplex::PatProcessor::default();
        let section = make_test_data(|w| {
            w.write::<8, u32>(0x00)?; // table_id
            w.write_bit(true)?; // section_syntax_indicator
            w.write_bit(false)?; // private_indicator
            w.write::<2, u32>(3)?; // reserved
            w.write::<12, u32>(1022)?; // section_length (> 1021 limit)
                                       // table syntax header
            w.write::<16, u32>(0)?;
            w.write::<2, u32>(3)?;
            w.write::<5, u32>(0)?;
            w.write::<1, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            w.write::<32, u32>(0) // CRC
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(ctx.changeset.updates.is_empty());
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::SectionTooLarge {
                length: 1022,
                limit: 1021,
                ..
            }]
        );
    }

    #[test]
    fn pat_entry_parse_error() {
        let mut processor = demultiplex::PatProcessor::default();
        // section_length covers the table syntax header (5 bytes) + 3 bytes of
        // truncated PAT entry + 4 bytes CRC = 12
        let section = make_test_data(|w| {
            w.write::<8, u32>(0x00)?; // table_id
            w.write_bit(true)?; // section_syntax_indicator
            w.write_bit(false)?; // private_indicator
            w.write::<2, u32>(3)?; // reserved
            w.write::<12, u32>(12)?; // section_length
                                     // table syntax header
            w.write::<16, u32>(0)?;
            w.write::<2, u32>(3)?;
            w.write::<5, u32>(0)?;
            w.write::<1, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            // truncated PAT entry: only 3 bytes instead of required 4
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<32, u32>(0) // CRC
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(ctx.changeset.updates.is_empty());
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::PatEntryParseError { .. }]
        );
    }

    // ---- PMT error path tests ----

    #[test]
    fn pmt_invalid_table_id() {
        let pid = packet::Pid::new(101);
        let mut processor = demultiplex::PmtProcessor::new(pid, 1001);
        // section_length = 5 (table syntax header) + 4 (PMT HEADER_SIZE) + 4 (CRC) = 13
        let section = make_test_data(|w| {
            w.write::<8, u32>(0xFF)?; // wrong table_id
            w.write_bit(true)?;
            w.write_bit(false)?;
            w.write::<2, u32>(3)?;
            w.write::<12, u32>(13)?; // section_length
            w.write::<16, u32>(0)?;
            w.write::<2, u32>(3)?;
            w.write::<5, u32>(0)?;
            w.write::<1, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            // minimal valid PMT payload (4 bytes)
            w.write::<3, u32>(7)?; // reserved
            w.write::<13, u32>(123)?; // pcr_pid
            w.write::<4, u32>(15)?; // reserved
            w.write::<12, u32>(0)?; // program_info_length
            w.write::<32, u32>(0) // CRC
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(ctx.changeset.updates.is_empty());
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::InvalidTableId { actual: 0xFF, .. }]
        );
    }

    #[test]
    fn pmt_section_too_large() {
        let pid = packet::Pid::new(101);
        let mut processor = demultiplex::PmtProcessor::new(pid, 1001);
        let section = make_test_data(|w| {
            w.write::<8, u32>(0x02)?; // table_id
            w.write_bit(true)?;
            w.write_bit(false)?;
            w.write::<2, u32>(3)?;
            w.write::<12, u32>(1022)?; // section_length (> 1021 limit)
            w.write::<16, u32>(0)?;
            w.write::<2, u32>(3)?;
            w.write::<5, u32>(0)?;
            w.write::<1, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            w.write::<32, u32>(0)
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(ctx.changeset.updates.is_empty());
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::SectionTooLarge {
                length: 1022,
                limit: 1021,
                ..
            }]
        );
    }

    #[test]
    fn pmt_from_bytes_error() {
        let pid = packet::Pid::new(101);
        let mut processor = demultiplex::PmtProcessor::new(pid, 1001);
        // section_length=9 means only 9 bytes after the common header.
        // 5 bytes table_syntax_header + 4 bytes CRC = 9, leaving 0 bytes for PMT payload.
        // PmtSection::from_bytes() needs at least 4 bytes (HEADER_SIZE), so this will fail.
        let section = make_test_data(|w| {
            w.write::<8, u32>(0x02)?; // table_id
            w.write_bit(true)?;
            w.write_bit(false)?;
            w.write::<2, u32>(3)?;
            w.write::<12, u32>(9)?; // section_length
            w.write::<16, u32>(0)?;
            w.write::<2, u32>(3)?;
            w.write::<5, u32>(0)?;
            w.write::<1, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            w.write::<32, u32>(0) // CRC
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(ctx.changeset.updates.is_empty());
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::PmtParseError { .. }]
        );
    }

    #[test]
    fn pmt_stream_parse_error() {
        let pid = packet::Pid::new(101);
        let mut processor = demultiplex::PmtProcessor::new(pid, 1001);
        // Build a valid PMT header but with a truncated stream entry (3 bytes instead of 5)
        let section = make_test_data(|w| {
            w.write::<8, u32>(0x02)?; // table_id
            w.write_bit(true)?;
            w.write_bit(false)?;
            w.write::<2, u32>(3)?;
            w.write::<12, u32>(16)?; // section_length
                                     // table syntax header
            w.write::<16, u32>(0)?;
            w.write::<2, u32>(3)?;
            w.write::<5, u32>(0)?;
            w.write::<1, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            // PMT payload
            w.write::<3, u32>(7)?; // reserved
            w.write::<13, u32>(123)?; // pcr_pid
            w.write::<4, u32>(15)?; // reserved
            w.write::<12, u32>(0)?; // program_info_length
                                    // truncated stream entry: only 3 bytes, need 5
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            w.write::<32, u32>(0) // CRC
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(ctx.changeset.updates.is_empty());
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::PmtParseError { .. }]
        );
    }

    // ---- TSDT error path tests ----

    struct MockTsdtConsumer {
        called: bool,
    }
    impl super::TsdtConsumer<NullDemuxContext> for MockTsdtConsumer {
        fn tsdt(
            &mut self,
            _ctx: &mut NullDemuxContext,
            _header: &psi::TableSyntaxHeader<'_>,
            _section: &super::TsdtSection<'_>,
        ) {
            self.called = true;
        }
    }

    #[test]
    fn tsdt_invalid_table_id() {
        let consumer = MockTsdtConsumer { called: false };
        let mut processor = super::TsdtProcessor::new(consumer);
        let section = make_test_data(|w| {
            w.write::<8, u32>(0xFF)?; // wrong table_id
            w.write_bit(true)?;
            w.write_bit(false)?;
            w.write::<2, u32>(3)?;
            w.write::<12, u32>(9)?;
            w.write::<16, u32>(0)?;
            w.write::<2, u32>(3)?;
            w.write::<5, u32>(0)?;
            w.write::<1, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            w.write::<32, u32>(0)
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(!processor.consumer.called);
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::InvalidTableId { actual: 0xFF, .. }]
        );
    }

    #[test]
    fn tsdt_section_too_large() {
        let consumer = MockTsdtConsumer { called: false };
        let mut processor = super::TsdtProcessor::new(consumer);
        let section = make_test_data(|w| {
            w.write::<8, u32>(0x03)?; // correct table_id
            w.write_bit(true)?;
            w.write_bit(false)?;
            w.write::<2, u32>(3)?;
            w.write::<12, u32>(1022)?; // section_length (> 1021 limit)
            w.write::<16, u32>(0)?;
            w.write::<2, u32>(3)?;
            w.write::<5, u32>(0)?;
            w.write::<1, u32>(1)?;
            w.write::<8, u32>(0)?;
            w.write::<8, u32>(0)?;
            w.write::<32, u32>(0)
        });
        let header = psi::SectionCommonHeader::new(&section[..psi::SectionCommonHeader::SIZE]);
        let table_syntax_header =
            psi::TableSyntaxHeader::new(&section[psi::SectionCommonHeader::SIZE..]);
        let mut ctx = NullDemuxContext::new();
        processor.section(&mut ctx, &header, &table_syntax_header, &section[..]);
        assert!(!processor.consumer.called);
        assert_matches!(
            ctx.errors.as_slice(),
            [crate::error::DemuxError::SectionTooLarge {
                length: 1022,
                limit: 1021,
                ..
            }]
        );
    }

    #[test]
    fn filters() {
        let mut filters = Filters::<NullPacketFilter<NullDemuxContext>>::default();
        assert!(!filters.contains(Pid::PAT));
        assert!(filters.get(Pid::PAT).is_none());
        filters.insert(Pid::PAT, NullPacketFilter::default());
        assert!(filters.contains(Pid::PAT));
        assert!(filters.get(Pid::PAT).is_some());
        filters.remove(Pid::PAT);
        assert!(!filters.contains(Pid::PAT));
        assert!(filters.get(Pid::PAT).is_none());
    }

    #[test]
    fn bad_sync() {
        let mut buf = hex!("474000150000B00D0001C100000001E1E02D507804FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF")
            .to_vec();
        buf[0] = 0; // owerwrite the sync byte with an invalid valud
        let mut ctx = NullDemuxContext::new();
        let mut deplex = demultiplex::Demultiplex::new(&mut ctx);
        deplex.push(&mut ctx, &buf[..]);
        // while we don't assert anything yet, the code should not panic
    }

    #[test]
    fn unknown_pid() {
        let mut buf = hex!("474000150000B00D0001C100000001E1E02D507804FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF")
            .to_vec();
        let new_pid: u16 = 123;
        assert_eq!(new_pid & 0b1110_0000_0000_0000, 0);
        buf[1] = buf[1] & 0b1110_0000 | ((new_pid >> 8) as u8);
        buf[2] = (new_pid & 0xff) as u8;
        // a single sync-byte - too short since a full 188 byte packet is expected
        let mut ctx = NullDemuxContext::new();
        let mut deplex = demultiplex::Demultiplex::new(&mut ctx);
        assert!(!deplex.processor_by_pid.contains(Pid::new(new_pid)));
        deplex.push(&mut ctx, &buf[..]);
        // discovery of a packet with a new PID should case a processor to be registered for that
        // PID
        assert!(deplex.processor_by_pid.contains(Pid::new(new_pid)));
    }

    #[test]
    fn ignore_scrambled_packet() {
        let mut ctx = NullDemuxContext::new();
        let mut deplex = demultiplex::Demultiplex::new(&mut ctx);
        let count = CountPacketFilter { count: 0 };
        deplex
            .processor_by_pid
            .insert(Pid::STUFFING, NullFilterSwitch::Count(count));

        let mut buf = hex!("47400015FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF")
            .to_vec();
        let new_pid: u16 = Pid::STUFFING.into();
        assert_eq!(new_pid & 0b1110_0000_0000_0000, 0);
        buf[1] = buf[1] & 0b1110_0000 | ((new_pid >> 8) as u8);
        buf[2] = (new_pid & 0xff) as u8;

        deplex.push(&mut ctx, &buf);
        // the packet was unscrambled, so we expect call-count to increase by 1
        if let Some(NullFilterSwitch::Count(count)) = deplex.processor_by_pid.get(Pid::STUFFING) {
            assert_eq!(count.count, 1);
        } else {
            unreachable!()
        }

        let new_transport_scrambling_control = 1;
        buf[3] = buf[3] & 0b0011_1111 | (new_transport_scrambling_control << 6);

        deplex.push(&mut ctx, &buf);
        // the packet was scrambled, so we don't expect the packet filter to have been called a
        // second time - count should remain at 1
        if let Some(NullFilterSwitch::Count(count)) = deplex.processor_by_pid.get(Pid::STUFFING) {
            assert_eq!(count.count, 1);
        } else {
            unreachable!()
        }
    }

    #[test]
    fn ignore_error_packet() {
        let mut ctx = NullDemuxContext::new();
        let mut deplex = demultiplex::Demultiplex::new(&mut ctx);
        let count = CountPacketFilter { count: 0 };
        deplex
            .processor_by_pid
            .insert(Pid::STUFFING, NullFilterSwitch::Count(count));

        let mut buf = hex!("47400015FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF")
            .to_vec();
        let new_pid: u16 = Pid::STUFFING.into();
        assert_eq!(new_pid & 0b1110_0000_0000_0000, 0);
        buf[1] = buf[1] & 0b1110_0000 | ((new_pid >> 8) as u8);
        buf[2] = (new_pid & 0xff) as u8;

        deplex.push(&mut ctx, &buf);
        // the packet was good, so we expect call-count to increase by 1
        if let Some(NullFilterSwitch::Count(count)) = deplex.processor_by_pid.get(Pid::STUFFING) {
            assert_eq!(count.count, 1);
        } else {
            unreachable!()
        }

        // set the transport_error_indicator
        buf[1] |= 0b1000_0000;

        deplex.push(&mut ctx, &buf);
        // the packet has error_indicator, so we don't expect the packet filter to have been called
        // a second time - count should remain at 1
        if let Some(NullFilterSwitch::Count(count)) = deplex.processor_by_pid.get(Pid::STUFFING) {
            assert_eq!(count.count, 1);
        } else {
            unreachable!()
        }
    }
}
