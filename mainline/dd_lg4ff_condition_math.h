/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Software condition effects for the G923's classic engine.
 *
 * The classic engine hands SPRING, DAMPER, FRICTION and INERTIA to the
 * wheel's firmware as slot commands; the firmware computes the force from
 * the rim's position and speed. That force never exists in the driver, so
 * it is missing from anything that drives the motor some other way. The
 * TrueForce stream is such a way: while it runs, the G923 follows the
 * stream and ignores the slot commands, and logi-tf-sim can only mix in
 * what the driver publishes.
 *
 * These helpers compute an equivalent force in software, from the steering
 * axis the wheel reports, so the driver can publish it next to ffb_output.
 * The formula and scaling are the direct-drive engine's
 * (hidpp_dd_condition_force, velocity in counts per millisecond times 256),
 * so both engines agree on what a game's coefficient means.
 *
 * Header-only and free of kernel state, like hidpp_dd_effect_math.h: it
 * builds in the kernel and in tests/effect-math/.
 */
#ifndef DD_LG4FF_CONDITION_MATH_H
#define DD_LG4FF_CONDITION_MATH_H

#include "hidpp_dd_effect_math.h"

#ifdef __KERNEL__
#include <linux/math64.h>
#define DD_LG4FF_DIV_S64(a, b) div64_s64((a), (b))
#else
#include <stdbool.h>
#define DD_LG4FF_DIV_S64(a, b) ((a) / (b))
#endif

/*
 * Milliseconds without a new position before the held velocity drops to
 * zero. The G923 reports position about every 2 to 2.5 ms; a gap longer
 * than three reports means the rim has stopped.
 */
#define DD_LG4FF_VEL_HOLD_MS	8

struct dd_lg4ff_vel_tracker {
	s64 prev_ts_ns;		/* arrival time of prev_pos */
	s64 last_tick_ns;	/* time of the previous update */
	s32 vel;		/* counts per millisecond, signed */
	u16 prev_pos;
	bool primed;
};

/*
 * Advance the tracker to the newest position (raw 0..65535, 0x8000 centre)
 * that arrived at pos_ts_ns, as seen at now_ns, and return the velocity in
 * counts per millisecond.
 *
 * Velocity comes from the real time between two reports, not from timer
 * ticks: the G923's reports and the engine's 2 ms timer drift past each
 * other, and counting ticks would double or halve the velocity at those
 * reports (the whine of issue #85 on the direct-drive engine). Between
 * reports the last velocity is held, and once no report has arrived for
 * DD_LG4FF_VEL_HOLD_MS the wheel is taken to have stopped.
 */
static inline s32 dd_lg4ff_vel_update(struct dd_lg4ff_vel_tracker *t,
				      u16 pos, s64 pos_ts_ns, s64 now_ns)
{
	s32 delta;
	s64 dt;
	s32 vel;

	if (!t->primed) {
		t->prev_pos = pos;
		t->prev_ts_ns = pos_ts_ns;
		t->last_tick_ns = now_ns;
		t->vel = 0;
		t->primed = true;
		return 0;
	}
	t->last_tick_ns = now_ns;

	if (pos == t->prev_pos) {
		if (now_ns - t->prev_ts_ns >= (s64)DD_LG4FF_VEL_HOLD_MS * 1000000)
			t->vel = 0;
		return t->vel;
	}

	delta = (s32)(s16)(u16)(pos - t->prev_pos);
	dt = pos_ts_ns - t->prev_ts_ns;
	if (dt > 0) {
		s64 num = (s64)delta * 1000000 + (delta >= 0 ? dt / 2 : -dt / 2);

		vel = (s32)DD_LG4FF_DIV_S64(num, dt);
	} else {
		vel = delta;
	}
	if (!vel)
		vel = delta > 0 ? 1 : -1;	/* keep the direction */

	t->vel = vel;
	t->prev_pos = pos;
	t->prev_ts_ns = pos_ts_ns;
	return vel;
}

/*
 * The force one condition effect asks for, before the wheel gain.
 *
 * pos_signed is the rim position relative to centre (-0x8000..0x7fff),
 * vel the tracker's velocity. spring_level and damper_level are the
 * per-class levels in percent, the same ones the firmware slots get.
 *
 * FRICTION and INERTIA run as DAMPER, which is what the classic engine
 * sends the firmware for them on this wheel (it has no friction
 * capability; see dd_lg4ff_play_effect), so the software force matches
 * what the rim feels when the firmware plays the slot.
 */
static inline s32 dd_lg4ff_condition_software(int type,
					      const struct ff_condition_effect *c,
					      s32 pos_signed, s32 vel,
					      u32 spring_level, u32 damper_level)
{
	s32 metric;

	switch (type) {
	case FF_SPRING:
		return (s32)DD_LG4FF_DIV_S64((s64)hidpp_dd_condition_force(c, pos_signed) *
					     spring_level, (s64)100);
	case FF_DAMPER:
	case FF_FRICTION:
	case FF_INERTIA:
		metric = clamp(vel * 256, (s32)S16_MIN, (s32)S16_MAX);
		return (s32)DD_LG4FF_DIV_S64((s64)hidpp_dd_condition_force(c, metric) *
					     damper_level, (s64)100);
	default:
		return 0;
	}
}

/*
 * Scale a summed software condition force by the engine gain
 * (0..0xffff) and saturate it to the s16 range ffb_output uses.
 */
static inline s32 dd_lg4ff_condition_scale(s64 sum, u32 gain)
{
	s64 scaled = DD_LG4FF_DIV_S64(sum * (s64)gain, (s64)0xffff);

	if (scaled > S16_MAX)
		return S16_MAX;
	if (scaled < S16_MIN)
		return S16_MIN;
	return (s32)scaled;
}

#endif /* DD_LG4FF_CONDITION_MATH_H */
