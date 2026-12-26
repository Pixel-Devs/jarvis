package focus

import (
	"fmt"
	"strconv"
	"strings"
	"sync"
	"time"

	"jarvis/services/core-go/internal/events"
)

const (
	ModeManual   = "manual"
	ModeAuto     = "auto"
	ModeSchedule = "schedule"

	MaxDigestBatchItems   = 50
	MaxDigestPayloadBytes = 256 * 1024
)

// RouteDecision describes how an incoming jarvis.events.in.<app> event should be handled.
type RouteDecision int

const (
	RouteImmediate RouteDecision = iota
	RouteUrgentImmediate
	RouteRetained
)

// Ackable abstracts the JetStream acknowledgement operations needed for crash-safe focus retention.
type Ackable interface {
	AckSync() error
	Nak() error
	InProgress() error
	StreamSeq() uint64
}

// TimeWindow represents a daily [start, end) minute-of-day window (0..1439).
// Overnight ranges (e.g. 22:00-07:00) have start > end.
type TimeWindow struct {
	startMin int
	endMin   int
}

func (w TimeWindow) contains(minuteOfDay int) bool {
	if w.startMin < w.endMin {
		return minuteOfDay >= w.startMin && minuteOfDay < w.endMin
	}
	return minuteOfDay >= w.startMin || minuteOfDay < w.endMin
}

// Schedule holds zero or more daily focus windows parsed from FOCUS_SCHEDULE.
type Schedule struct {
	windows []TimeWindow
	raw     string
}

// ParseSchedule parses "" or comma-separated HH:MM-HH:MM windows (e.g. "09:00-12:00,14:00-18:00" or "22:00-07:00").
func ParseSchedule(raw string) (Schedule, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return Schedule{}, nil
	}

	parts := strings.Split(trimmed, ",")
	windows := make([]TimeWindow, 0, len(parts))
	for _, part := range parts {
		token := strings.TrimSpace(part)
		if token == "" {
			return Schedule{}, fmt.Errorf("invalid FOCUS_SCHEDULE %q: empty window entry", raw)
		}
		startStr, endStr, ok := strings.Cut(token, "-")
		if !ok || strings.Contains(endStr, "-") {
			return Schedule{}, fmt.Errorf("invalid FOCUS_SCHEDULE window %q: expected HH:MM-HH:MM", token)
		}
		startMin, err := parseClockMinute(strings.TrimSpace(startStr))
		if err != nil {
			return Schedule{}, fmt.Errorf("invalid FOCUS_SCHEDULE start %q: %w", startStr, err)
		}
		endMin, err := parseClockMinute(strings.TrimSpace(endStr))
		if err != nil {
			return Schedule{}, fmt.Errorf("invalid FOCUS_SCHEDULE end %q: %w", endStr, err)
		}
		if startMin == endMin {
			return Schedule{}, fmt.Errorf("invalid FOCUS_SCHEDULE window %q: start and end must differ", token)
		}
		windows = append(windows, TimeWindow{startMin: startMin, endMin: endMin})
	}
	return Schedule{windows: windows, raw: trimmed}, nil
}

func parseClockMinute(raw string) (int, error) {
	hhStr, mmStr, ok := strings.Cut(raw, ":")
	if !ok || len(hhStr) != 2 || len(mmStr) != 2 {
		return 0, fmt.Errorf("expected HH:MM")
	}
	for i := 0; i < 2; i++ {
		if hhStr[i] < '0' || hhStr[i] > '9' || mmStr[i] < '0' || mmStr[i] > '9' {
			return 0, fmt.Errorf("expected ASCII digits HH:MM")
		}
	}
	hh, err := strconv.Atoi(hhStr)
	if err != nil || hh < 0 || hh > 23 {
		return 0, fmt.Errorf("hour must be 00..23")
	}
	mm, err := strconv.Atoi(mmStr)
	if err != nil || mm < 0 || mm > 59 {
		return 0, fmt.Errorf("minute must be 00..59")
	}
	return hh*60 + mm, nil
}

// IsActive reports whether any configured window contains now (evaluated in now's location).
func (s Schedule) IsActive(now time.Time) bool {
	if len(s.windows) == 0 {
		return false
	}
	minute := now.Hour()*60 + now.Minute()
	for _, w := range s.windows {
		if w.contains(minute) {
			return true
		}
	}
	return false
}

// FocusState snapshots the current Focus Mode state.
type FocusState struct {
	Enabled   bool
	Mode      string
	Reason    string
	ExpiresAt time.Time
}

// RetainedEvent pairs a validated proactive event with its JetStream acknowledgement handle.
type RetainedEvent struct {
	Event events.ProactiveEvent
	Msg   Ackable
}

// FlushBatch identifies an in-flight batch removed from pending during 2-phase digest delivery.
type FlushBatch struct {
	id    uint64
	Items []RetainedEvent
}

// Events returns only the proactive event values in the batch.
func (b *FlushBatch) Events() []events.ProactiveEvent {
	if b == nil || len(b.Items) == 0 {
		return nil
	}
	out := make([]events.ProactiveEvent, len(b.Items))
	for i, item := range b.Items {
		out[i] = item.Event
	}
	return out
}

// IngestOutcome reports how an incoming event was routed and whether expiration triggered a flush.
type IngestOutcome struct {
	Route        RouteDecision
	Duplicate    bool
	StateChanged bool
	ShouldFlush  bool
}

// CommandOutcome reports the result of applying a jarvis.sys.focus command.
type CommandOutcome struct {
	State        FocusState
	StateChanged bool
	ShouldFlush  bool
	ForceDigest  bool
}

// Controller manages thread-safe Focus Mode state, optional schedule windows, and 2-phase JetStream retention.
type Controller struct {
	mu                 sync.Mutex
	schedule           Schedule
	nowFn              func() time.Time
	state              FocusState
	scheduleSuppressed bool
	wasScheduleActive  bool
	pending            []RetainedEvent
	inFlight           map[uint64][]RetainedEvent
	seenSeqs           map[uint64]struct{}
	nextBatchID        uint64
}

// NewController constructs a Controller and applies the initial schedule state.
func NewController(schedule Schedule, nowFn func() time.Time) *Controller {
	if nowFn == nil {
		nowFn = time.Now
	}
	now := nowFn()
	schedActive := schedule.IsActive(now)
	c := &Controller{
		schedule:          schedule,
		nowFn:             nowFn,
		wasScheduleActive: schedActive,
		inFlight:          make(map[uint64][]RetainedEvent),
		seenSeqs:          make(map[uint64]struct{}),
	}
	if schedActive {
		c.state = FocusState{
			Enabled: true,
			Mode:    ModeSchedule,
			Reason:  "schedule",
		}
	}
	return c
}

// State returns a snapshot of the current FocusState.
func (c *Controller) State() FocusState {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.state
}

// Snapshot atomically captures both FocusState and unacknowledged retained count.
func (c *Controller) Snapshot() (FocusState, int) {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.state, c.pendingCountLocked()
}

// PendingCount returns the total count of unacknowledged retained events (pending + in-flight).
func (c *Controller) PendingCount() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.pendingCountLocked()
}

func (c *Controller) pendingCountLocked() int {
	total := len(c.pending)
	for _, batch := range c.inFlight {
		total += len(batch)
	}
	return total
}

func (c *Controller) reconcileLocked(now time.Time) (stateChanged bool, shouldFlush bool) {
	prevEnabled := c.state.Enabled
	if c.state.Enabled && !c.state.ExpiresAt.IsZero() && !now.Before(c.state.ExpiresAt) {
		c.state = FocusState{}
		stateChanged = true
	}

	schedActive := c.schedule.IsActive(now)
	if !schedActive {
		c.scheduleSuppressed = false
		if c.state.Enabled && c.state.Mode == ModeSchedule {
			c.state = FocusState{}
			stateChanged = true
		}
	} else if !c.wasScheduleActive {
		// Entering a new schedule window activates focus unless already enabled manually.
		c.scheduleSuppressed = false
		if !c.state.Enabled {
			c.state = FocusState{
				Enabled: true,
				Mode:    ModeSchedule,
				Reason:  "schedule",
			}
			stateChanged = true
		}
	} else if !c.state.Enabled && !c.scheduleSuppressed {
		c.state = FocusState{
			Enabled: true,
			Mode:    ModeSchedule,
			Reason:  "schedule",
		}
		stateChanged = true
	}
	c.wasScheduleActive = schedActive

	if (prevEnabled && !c.state.Enabled && c.pendingCountLocked() > 0) || (!c.state.Enabled && len(c.pending) > 0) {
		shouldFlush = true
	}
	return stateChanged, shouldFlush
}

// Tick advances expiration timers and schedule window transitions.
func (c *Controller) Tick() (stateChanged bool, shouldFlush bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.reconcileLocked(c.nowFn())
}

// ApplyCommand applies a validated jarvis.sys.focus command obeying manual/schedule/auto precedence.
func (c *Controller) ApplyCommand(cmd events.FocusCommand) CommandOutcome {
	c.mu.Lock()
	defer c.mu.Unlock()

	now := c.nowFn()
	// Capture prev BEFORE reconcileLocked so manual renewal or toggle at the exact
	// expiry instant does not trigger a spurious flush while Focus Mode stays ON.
	prev := c.state
	reconciledChanged, _ := c.reconcileLocked(now)
	stateChanged := reconciledChanged

	if cmd.Action == events.FocusActionDigest {
		return CommandOutcome{
			State:        c.state,
			StateChanged: stateChanged,
			ShouldFlush:  true,
			ForceDigest:  true,
		}
	}

	var targetEnabled bool
	switch cmd.Action {
	case events.FocusActionToggle:
		targetEnabled = !prev.Enabled
	case events.FocusActionSet:
		targetEnabled = cmd.Enabled
	}

	schedActive := c.schedule.IsActive(now)

	if cmd.Mode == events.FocusModeAuto {
		// Auto-focus never overrides active manual or schedule focus, never breaks manual
		// schedule suppression, and never disables an active schedule.
		if c.state.Enabled && (c.state.Mode == ModeManual || c.state.Mode == ModeSchedule) {
			return CommandOutcome{
				State:        c.state,
				StateChanged: c.state != prev,
				ShouldFlush:  prev.Enabled && !c.state.Enabled && c.pendingCountLocked() > 0,
			}
		}
		if schedActive && ((targetEnabled && c.scheduleSuppressed) || !targetEnabled) {
			return CommandOutcome{
				State:        c.state,
				StateChanged: c.state != prev,
				ShouldFlush:  prev.Enabled && !c.state.Enabled && c.pendingCountLocked() > 0,
			}
		}
		if targetEnabled {
			reason := cmd.Reason
			if reason == "" {
				reason = "auto"
			}
			var expiresAt time.Time
			if cmd.DurationMin > 0 {
				expiresAt = now.Add(time.Duration(cmd.DurationMin) * time.Minute)
			}
			c.state = FocusState{
				Enabled:   true,
				Mode:      ModeAuto,
				Reason:    reason,
				ExpiresAt: expiresAt,
			}
		} else {
			c.state = FocusState{}
		}
	} else {
		// Manual mode takes precedence over auto and can suppress an active schedule window until it ends.
		if targetEnabled {
			c.scheduleSuppressed = false
			reason := cmd.Reason
			if reason == "" {
				reason = "manual"
			}
			var expiresAt time.Time
			if cmd.DurationMin > 0 {
				expiresAt = now.Add(time.Duration(cmd.DurationMin) * time.Minute)
			}
			c.state = FocusState{
				Enabled:   true,
				Mode:      ModeManual,
				Reason:    reason,
				ExpiresAt: expiresAt,
			}
		} else {
			if schedActive {
				c.scheduleSuppressed = true
			}
			c.state = FocusState{}
		}
	}

	if c.state != prev {
		stateChanged = true
	}
	shouldFlush := (prev.Enabled && !c.state.Enabled && c.pendingCountLocked() > 0) ||
		(!c.state.Enabled && len(c.pending) > 0)

	return CommandOutcome{
		State:        c.state,
		StateChanged: stateChanged,
		ShouldFlush:  shouldFlush,
	}
}

// Ingest evaluates whether an incoming event bypasses focus or is retained for the digest.
// Redelivered JetStream messages already tracked by stream sequence are deduplicated safely.
func (c *Controller) Ingest(ev events.ProactiveEvent, msg Ackable) IngestOutcome {
	var dupToProgress Ackable

	c.mu.Lock()
	stateChanged, shouldFlush := c.reconcileLocked(c.nowFn())

	var seq uint64
	if msg != nil {
		seq = msg.StreamSeq()
	}

	// Deduplicate redeliveries even if Focus Mode just expired on this exact tick.
	if seq > 0 {
		if _, exists := c.seenSeqs[seq]; exists {
			c.replaceHandleLocked(seq, msg)
			dupToProgress = msg
			c.mu.Unlock()
			if dupToProgress != nil {
				_ = dupToProgress.InProgress()
			}
			return IngestOutcome{
				Route:        RouteRetained,
				Duplicate:    true,
				StateChanged: stateChanged,
				ShouldFlush:  shouldFlush,
			}
		}
	}

	var outcome IngestOutcome
	if ev.Priority == "urgent" {
		outcome = IngestOutcome{
			Route:        RouteUrgentImmediate,
			StateChanged: stateChanged,
			ShouldFlush:  shouldFlush,
		}
	} else if !c.state.Enabled {
		outcome = IngestOutcome{
			Route:        RouteImmediate,
			StateChanged: stateChanged,
			ShouldFlush:  shouldFlush,
		}
	} else {
		// Drop arbitrary Metadata before retaining so pending events stay memory-bounded.
		ev.Metadata = nil
		if seq > 0 {
			c.seenSeqs[seq] = struct{}{}
		}
		c.pending = append(c.pending, RetainedEvent{Event: ev, Msg: msg})
		outcome = IngestOutcome{
			Route:        RouteRetained,
			StateChanged: stateChanged,
			ShouldFlush:  shouldFlush,
		}
	}
	c.mu.Unlock()

	return outcome
}

func (c *Controller) replaceHandleLocked(seq uint64, msg Ackable) {
	for i := range c.pending {
		if c.pending[i].Msg != nil && c.pending[i].Msg.StreamSeq() == seq {
			c.pending[i].Msg = msg
			return
		}
	}
	for id, batch := range c.inFlight {
		for i := range batch {
			if batch[i].Msg != nil && batch[i].Msg.StreamSeq() == seq {
				batch[i].Msg = msg
				c.inFlight[id] = batch
				return
			}
		}
	}
}

func estimateEventDigestBytes(ev events.ProactiveEvent) int {
	// Conservative upper bound covering DigestItem JSON + deterministic bullet line + JSON escaping.
	return 256 + 2*(len(ev.App)+len(ev.Title)+len(ev.Sender)) + 2*min(len(ev.Body), 600)
}

// BeginFlush atomically moves a bounded chunk of pending items (<= MaxDigestBatchItems
// and <= MaxDigestPayloadBytes) into an in-flight batch safe for NATS 1 MiB max_payload.
func (c *Controller) BeginFlush() *FlushBatch {
	return c.BeginFlushMax(MaxDigestBatchItems, MaxDigestPayloadBytes)
}

// BeginFlushMax moves up to maxItems (and estimated maxBytes) from pending into an in-flight batch.
func (c *Controller) BeginFlushMax(maxItems, maxBytes int) *FlushBatch {
	c.mu.Lock()
	defer c.mu.Unlock()
	if len(c.pending) == 0 {
		return nil
	}
	if maxItems <= 0 {
		maxItems = len(c.pending)
	}
	if maxBytes <= 0 {
		maxBytes = MaxDigestPayloadBytes
	}

	count := 0
	estBytes := 0
	for count < len(c.pending) && count < maxItems {
		sz := estimateEventDigestBytes(c.pending[count].Event)
		if count > 0 && estBytes+sz > maxBytes {
			break
		}
		estBytes += sz
		count++
	}

	c.nextBatchID++
	id := c.nextBatchID
	items := make([]RetainedEvent, count)
	copy(items, c.pending[:count])
	remaining := len(c.pending) - count
	if remaining == 0 {
		c.pending = nil
	} else {
		rest := make([]RetainedEvent, remaining)
		copy(rest, c.pending[count:])
		c.pending = rest
	}
	c.inFlight[id] = items
	return &FlushBatch{id: id, Items: items}
}

// CommitFlush synchronously Acks every message in the batch outside the mutex and clears
// seenSeqs only for sequences whose AckSync succeeded. Returns any AckSync errors.
// Call CommitFlush ONLY after jarvis.agent.digest has been successfully published.
func (c *Controller) CommitFlush(batch *FlushBatch) []error {
	if batch == nil {
		return nil
	}
	c.mu.Lock()
	tracked := make([]RetainedEvent, len(c.inFlight[batch.id]))
	copy(tracked, c.inFlight[batch.id])
	c.mu.Unlock()

	var ackErrs []error
	ackedSeqs := make([]uint64, 0, len(tracked))
	for _, item := range tracked {
		if item.Msg == nil {
			continue
		}
		seq := item.Msg.StreamSeq()
		if err := item.Msg.AckSync(); err != nil {
			ackErrs = append(ackErrs, fmt.Errorf("seq %d: %w", seq, err))
			continue
		}
		if seq > 0 {
			ackedSeqs = append(ackedSeqs, seq)
		}
	}

	c.mu.Lock()
	delete(c.inFlight, batch.id)
	for _, seq := range ackedSeqs {
		delete(c.seenSeqs, seq)
	}
	c.mu.Unlock()
	return ackErrs
}

// RollbackFlush restores an unpublished batch to the front of the pending queue without Acking.
func (c *Controller) RollbackFlush(batch *FlushBatch) {
	if batch == nil {
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	tracked, exists := c.inFlight[batch.id]
	if !exists {
		return
	}
	delete(c.inFlight, batch.id)
	if len(tracked) == 0 {
		return
	}
	restored := make([]RetainedEvent, 0, len(tracked)+len(c.pending))
	restored = append(restored, tracked...)
	restored = append(restored, c.pending...)
	c.pending = restored
}

// SendInProgress extends JetStream AckWait for all pending and in-flight retained messages.
func (c *Controller) SendInProgress() {
	c.mu.Lock()
	handles := make([]Ackable, 0, c.pendingCountLocked())
	for _, item := range c.pending {
		if item.Msg != nil {
			handles = append(handles, item.Msg)
		}
	}
	for _, batch := range c.inFlight {
		for _, item := range batch {
			if item.Msg != nil {
				handles = append(handles, item.Msg)
			}
		}
	}
	c.mu.Unlock()

	for _, msg := range handles {
		_ = msg.InProgress()
	}
}

// NakAll releases all pending and in-flight messages back to JetStream during graceful shutdown.
func (c *Controller) NakAll() {
	c.mu.Lock()
	handles := make([]Ackable, 0, c.pendingCountLocked())
	for _, item := range c.pending {
		if item.Msg != nil {
			handles = append(handles, item.Msg)
		}
	}
	for _, batch := range c.inFlight {
		for _, item := range batch {
			if item.Msg != nil {
				handles = append(handles, item.Msg)
			}
		}
	}
	c.pending = nil
	c.inFlight = make(map[uint64][]RetainedEvent)
	c.seenSeqs = make(map[uint64]struct{})
	c.mu.Unlock()

	for _, msg := range handles {
		_ = msg.Nak()
	}
}
