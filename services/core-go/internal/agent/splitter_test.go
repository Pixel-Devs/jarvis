package agent

import (
	"reflect"
	"testing"
)

func TestSentenceSplitter_SplitsOnPunctuationAndNewlines(t *testing.T) {
	sp := NewSentenceSplitter()

	var got []string
	got = append(got, sp.Push("Olá, tudo bem? ")...)
	got = append(got, sp.Push("Eu sou o Jarvis! ")...)
	got = append(got, sp.Push("Linha um.\nLinha dois")...)
	if rem := sp.Flush(); rem != "" {
		got = append(got, rem)
	}

	want := []string{
		"Olá, tudo bem?",
		"Eu sou o Jarvis!",
		"Linha um.",
		"Linha dois",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %q, want %q", got, want)
	}
}

func TestSentenceSplitter_PreservesVersionsAndDecimals(t *testing.T) {
	sp := NewSentenceSplitter()

	var got []string
	deltas := []string{"Release ", "v0.1.0 ", "uses pi=", "3.14 ", "approximately. ", "Ready!"}
	for _, d := range deltas {
		got = append(got, sp.Push(d)...)
	}
	if rem := sp.Flush(); rem != "" {
		got = append(got, rem)
	}

	want := []string{
		"Release v0.1.0 uses pi=3.14 approximately.",
		"Ready!",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %q, want %q", got, want)
	}
}

func TestSentenceSplitter_StripsSplitThinkBlocks(t *testing.T) {
	sp := NewSentenceSplitter()

	var got []string
	chunks := []string{
		"<thi",
		"nk>secret reasoning. should not emit!",
		"\n</thi",
		"nk>\n\nFirst visible sentence. ",
		"Second part",
	}
	for _, c := range chunks {
		got = append(got, sp.Push(c)...)
	}
	if rem := sp.Flush(); rem != "" {
		got = append(got, rem)
	}

	want := []string{
		"First visible sentence.",
		"Second part",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %q, want %q", got, want)
	}
}

func TestSentenceSplitter_EmptyFlush(t *testing.T) {
	sp := NewSentenceSplitter()
	if got := sp.Push("<think>only thinking</think>   "); len(got) != 0 {
		t.Fatalf("expected no emitted sentences, got %v", got)
	}
	if rem := sp.Flush(); rem != "" {
		t.Fatalf("expected empty flush, got %q", rem)
	}
}
