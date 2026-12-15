/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Software condition effects for the G923's classic engine.
 *
 * The firmware computes SPRING/DAMPER/FRICTION/INERTIA from slot commands,
 * so that force never exists in the driver, and the TrueForce stream (which
 * the wheel follows instead of the slots) cannot carry it. These helpers
 * estimate it from the steering axis with the direct-drive engine's formula
 * and scaling. Header-only, so tests/effect-math/ builds it too.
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

/* No movement for this long (about three G923 reports) means the rim stopped. */
#define DD_LG4FF_VEL_HOLD_MS	8

struct dd_lg4ff_vel_tracker {
	s64 prev_ts_ns;		/* arrival time of prev_pos */
	s32 vel;		/* counts per millisecond */
	u16 prev_pos;
	bool primed;
};

/*
 * Velocity in counts per millisecond from the newest position (0..65535)
 * and its arrival time. Uses the real time between reports, not timer
 * ticks, which drift against the G923's report rate (issue #85). Holds the
 * last value between reports.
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
		t->vel = 0;
		t->primed = true;
		return 0;
	}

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
 * One condition effect's force before gain. Levels are percent. FRICTION
 * and INERTIA run as DAMPER, as the engine sends them to this wheel's
 * firmware (no friction capability; see dd_lg4ff_play_effect).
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

/* Apply the engine gain (0..0xffff) and saturate to s16. */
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
