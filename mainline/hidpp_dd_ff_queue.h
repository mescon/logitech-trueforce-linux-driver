/* SPDX-License-Identifier: GPL-2.0 */
/* A pure queue-key decision, shared with the userspace regression test. */
#ifndef HIDPP_DD_FF_QUEUE_H
#define HIDPP_DD_FF_QUEUE_H

enum hidpp_ff_queue_decision {
	HIDPP_FF_QUEUE_SKIP,
	HIDPP_FF_QUEUE_REPLACE,
	HIDPP_FF_QUEUE_STOP,
};

static inline enum hidpp_ff_queue_decision
hidpp_ff_queue_decide(int effect_id, int command,
		      int pending_effect_id, int pending_command)
{
	if (pending_effect_id != effect_id)
		return HIDPP_FF_QUEUE_SKIP;
	if (pending_command == command)
		return HIDPP_FF_QUEUE_REPLACE;
	return HIDPP_FF_QUEUE_STOP;
}

#endif /* HIDPP_DD_FF_QUEUE_H */
