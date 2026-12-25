package agent

import (
	"strings"
	"unicode"
)

const (
	thinkOpenTag  = "<think>"
	thinkCloseTag = "</think>"
)

// SentenceSplitter buffers streamed LLM text deltas, strips <think>...</think>
// blocks, and emits complete sentences for low-latency TTS and UI streaming.
type SentenceSplitter struct {
	rawPending strings.Builder
	inThink    bool
	visible    strings.Builder
}

// NewSentenceSplitter constructs an empty SentenceSplitter.
func NewSentenceSplitter() *SentenceSplitter {
	return &SentenceSplitter{}
}

// Push appends a streamed delta and returns any newly completed sentences.
func (s *SentenceSplitter) Push(delta string) []string {
	if delta == "" {
		return nil
	}
	s.rawPending.WriteString(delta)
	s.consumeRaw(false)
	return s.drainCompleteSentences()
}

// Flush drains any remaining buffered text (outside <think> blocks).
func (s *SentenceSplitter) Flush() string {
	s.consumeRaw(true)
	rem := strings.TrimSpace(s.visible.String())
	s.visible.Reset()
	return rem
}

// HasVisibleContent reports whether non-whitespace text outside <think> blocks
// is currently buffered in the splitter.
func (s *SentenceSplitter) HasVisibleContent() bool {
	return strings.TrimSpace(s.visible.String()) != ""
}

func (s *SentenceSplitter) consumeRaw(flushAll bool) {
	buf := s.rawPending.String()
	s.rawPending.Reset()

	for len(buf) > 0 {
		if s.inThink {
			if idx := strings.Index(buf, thinkCloseTag); idx != -1 {
				buf = buf[idx+len(thinkCloseTag):]
				s.inThink = false
				continue
			}
			if !flushAll {
				keep := trailingPrefixLen(buf, thinkCloseTag)
				if keep > 0 {
					s.rawPending.WriteString(buf[len(buf)-keep:])
				}
			}
			return
		}

		if idx := strings.Index(buf, thinkOpenTag); idx != -1 {
			s.visible.WriteString(buf[:idx])
			buf = buf[idx+len(thinkOpenTag):]
			s.inThink = true
			continue
		}

		if !flushAll {
			keep := trailingPrefixLen(buf, thinkOpenTag)
			if keep > 0 {
				s.visible.WriteString(buf[:len(buf)-keep])
				s.rawPending.WriteString(buf[len(buf)-keep:])
				return
			}
		}

		s.visible.WriteString(buf)
		return
	}
}

func trailingPrefixLen(s, tag string) int {
	maxKeep := len(tag) - 1
	if len(s) < maxKeep {
		maxKeep = len(s)
	}
	for k := maxKeep; k >= 1; k-- {
		if strings.HasSuffix(s, tag[:k]) {
			return k
		}
	}
	return 0
}

func (s *SentenceSplitter) drainCompleteSentences() []string {
	buf := s.visible.String()
	if buf == "" {
		return nil
	}

	var out []string
	start := 0

	for i := 0; i < len(buf); {
		b := buf[i]
		if b == '\n' {
			if seg := strings.TrimSpace(buf[start:i]); seg != "" {
				out = append(out, seg)
			}
			start = i + 1
			i = start
			continue
		}

		if isTerminalPunct(b) {
			j := i + 1
			for j < len(buf) && isTerminalPunct(buf[j]) {
				j++
			}
			if j < len(buf) && isSentenceBreakSpace(buf[j]) {
				candidate := strings.TrimSpace(buf[start:j])
				if candidate != "" && !isNumericListPrefix(candidate) {
					out = append(out, candidate)
					start = j + 1
					for start < len(buf) && (buf[start] == ' ' || buf[start] == '\t') {
						start++
					}
					i = start
					continue
				}
			}
			i = j
			continue
		}

		i++
	}

	if start > 0 {
		rest := buf[start:]
		s.visible.Reset()
		s.visible.WriteString(rest)
	}

	return out
}

func isTerminalPunct(b byte) bool {
	return b == '.' || b == '?' || b == '!'
}

func isSentenceBreakSpace(b byte) bool {
	return b == ' ' || b == '\t' || b == '\r' || b == '\n'
}

func isNumericListPrefix(s string) bool {
	if len(s) < 2 || s[len(s)-1] != '.' {
		return false
	}
	for _, r := range s[:len(s)-1] {
		if !unicode.IsDigit(r) {
			return false
		}
	}
	return true
}
