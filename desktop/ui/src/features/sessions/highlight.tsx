import { Fragment } from 'react'
import type { HighlightSegment } from './types'

export function renderHighlightSegments(segments: HighlightSegment[]) {
  return segments.map((seg, i) => (
    <Fragment key={i}>
      {seg.match
        ? <mark className="rounded-[3px] bg-warning/25 px-0.5 font-medium text-ink">{seg.text}</mark>
        : seg.text}
    </Fragment>
  ))
}
