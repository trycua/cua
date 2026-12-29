// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useLocalSearchParams, useRouter } from "expo-router";

import { Gated } from "../../src/features/auth/Gated";
import { StreamView } from "../../src/features/stream/StreamView";
import { useDesktopControl } from "../../src/features/stream/useDesktopControl";
import { useSpaceList } from "../../src/state/backend";

function Stream({ id }: { id: string }) {
  const router = useRouter();
  const { list } = useSpaceList();
  const { controlled, toggle } = useDesktopControl(id);
  const scene = list?.spaces.find((s) => s.id === id)?.scene ?? "blank";
  return (
    <StreamView
      spaceId={id}
      scene={scene}
      mode="full"
      controlled={controlled}
      // Opened from a link there is no screen behind this one.
      onClose={() => (router.canGoBack() ? router.back() : router.replace("/"))}
      onToggleControl={toggle}
    />
  );
}

export default function StreamRoute() {
  const { id } = useLocalSearchParams<{ id: string }>();
  return (
    <Gated>
      <Stream id={id} />
    </Gated>
  );
}
