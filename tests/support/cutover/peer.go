// Command cutover is the Go side of the synthetic handoff test: it drives the
// production models against a throwaway Postgres database and Redis DB 14.
package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"maps"
	"net"
	"net/url"
	"os"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	tgbotapi "github.com/go-telegram-bot-api/telegram-bot-api/v5"
	"github.com/sirupsen/logrus"
	"go.uber.org/zap"

	"github.com/nekomeowww/insights-bot/ent/feedbackchathistoriesrecapsreactions"
	"github.com/nekomeowww/insights-bot/internal/configs"
	"github.com/nekomeowww/insights-bot/internal/datastore"
	"github.com/nekomeowww/insights-bot/internal/models/chathistories"
	"github.com/nekomeowww/insights-bot/internal/models/tgchats"
	"github.com/nekomeowww/insights-bot/internal/services/autorecap"
	"github.com/nekomeowww/insights-bot/pkg/logger"
	"github.com/nekomeowww/insights-bot/pkg/tutils"
	"github.com/nekomeowww/insights-bot/pkg/types/telegram"
)

const (
	loopback = "127.0.0.1"

	chatA int64 = -1000000009101
	chatB int64 = -1000000009102
)

var (
	portPattern     = regexp.MustCompile(`^[1-9][0-9]{0,4}$`)
	passwordPattern = regexp.MustCompile(`^[0-9A-F]{48}$`)
	databasePattern = regexp.MustCompile(`^ib_test_[0-9a-f]{32}$`)

	ada = &tgbotapi.User{ID: 701, FirstName: "Ada", UserName: "ada"}
	bea = &tgbotapi.User{ID: 702, FirstName: "Bea", UserName: "bea"}

	groupA   = &tgbotapi.Chat{ID: chatA, Type: string(telegram.ChatTypeSuperGroup), Title: "Port A"}
	groupB   = &tgbotapi.Chat{ID: chatB, Type: string(telegram.ChatTypeSuperGroup), Title: "Port B"}
	privateA = &tgbotapi.Chat{ID: 701, Type: string(telegram.ChatTypePrivate)}
	privateB = &tgbotapi.Chat{ID: 702, Type: string(telegram.ChatTypePrivate)}

	variantsA = map[string]string{"en": "A light", "zh-TW": "A 燈", "zh-CN": "A 灯"}
	variantsB = map[string]string{"en": "B light", "zh-TW": "B 燈", "zh-CN": "B 灯"}
)

// failure is the only error that reaches stderr. It never carries the text of
// its cause, which may hold connection details.
type failure struct {
	stage string
	class string
}

func (f failure) Error() string {
	return f.stage + ": " + f.class
}

// fail reduces err to the type of its innermost cause.
func fail(stage string, err error) error {
	for cause := errors.Unwrap(err); cause != nil; cause = errors.Unwrap(err) {
		err = cause
	}

	return failure{stage, fmt.Sprintf("%T", err)}
}

func mismatch(stage string) error {
	return failure{stage, "mismatch"}
}

// errorFlag notices errors that production code logs without returning them,
// as queueing the automatic recaps does.
type errorFlag struct {
	seen atomic.Bool
}

func (*errorFlag) Levels() []logrus.Level {
	return []logrus.Level{logrus.PanicLevel, logrus.FatalLevel, logrus.ErrorLevel}
}

func (f *errorFlag) Fire(*logrus.Entry) error {
	f.seen.Store(true)

	return nil
}

type peer struct {
	config    *configs.Config
	lifecycle *tutils.EmtpyLifecycle
	log       *logger.Logger
	db        *datastore.Ent
	digger    *datastore.AutoRecapTimeCapsuleDigger
	chats     *tgchats.Model
	histories *chathistories.Model
}

func main() {
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "HANDOFF failed", err)
		os.Exit(1)
	}

	fmt.Println("HANDOFF ok", os.Args[1])
}

func run(args []string) (err error) {
	if len(args) != 1 {
		return failure{"arguments", "want one of open, seed, schedule, return"}
	}

	var operation func(*peer) error

	switch args[0] {
	case "open":
		operation = func(*peer) error { return nil }
	case "seed":
		operation = (*peer).seed
	case "schedule":
		operation = (*peer).schedule
	case "return":
		operation = (*peer).handBack
	default:
		return failure{"arguments", "want one of open, seed, schedule, return"}
	}

	config, err := loadConfig()
	if err != nil {
		return err
	}

	dropPostgresEnv()

	// Do not create a log file. Detect errors swallowed by the Go seeder
	// without recording message bodies or connection details.
	logged := &errorFlag{}
	log := &logger.Logger{LogrusLogger: logrus.New(), ZapLogger: zap.NewNop()}
	log.LogrusLogger.SetOutput(io.Discard)
	log.LogrusLogger.SetLevel(logrus.ErrorLevel)
	log.LogrusLogger.AddHook(logged)

	// The hooks collected here are never run: starting them would start the
	// recap worker.
	lifecycle := tutils.NewEmtpyLifecycle()

	db, err := datastore.NewEnt()(datastore.NewEntParams{Lifecycle: lifecycle, Configs: config})
	if err != nil {
		return fail("open postgres", err)
	}

	defer func() {
		if closeErr := db.Close(); closeErr != nil && err == nil {
			err = fail("close postgres", closeErr)
		}
	}()

	redis, err := datastore.NewRedis()(datastore.NewRedisParams{Configs: config})
	if err != nil {
		return fail("open redis", err)
	}
	defer redis.Close()

	p := &peer{config: config, lifecycle: lifecycle, log: log, db: db}

	if args[0] == "schedule" {
		p.digger, err = datastore.NewAutoRecapTimeCapsuleDigger()(datastore.NewAutoRecapTimeCapsuleDiggerParams{
			Lifecycle: lifecycle,
			Logger:    log,
			Redis:     redis,
		})
		if err != nil {
			return fail("open digger", err)
		}
	}

	p.chats, err = tgchats.NewModel()(tgchats.NewModelParams{
		Config: config,
		Ent:    db,
		Digger: p.digger,
		Logger: log,
	})
	if err != nil {
		return fail("open tgchats", err)
	}

	p.histories, err = chathistories.NewModel()(chathistories.NewModelParams{
		Lifecycle: lifecycle,
		Config:    config,
		Logger:    log,
		Ent:       db,
		Redis:     redis,
	})
	if err != nil {
		return fail("open chathistories", err)
	}

	err = operation(p)
	if err != nil {
		return err
	}
	if logged.seen.Load() {
		return failure{args[0], "logged error"}
	}

	return nil
}

// loadConfig validates the whole environment before anything is opened.
func loadConfig() (*configs.Config, error) {
	postgresPort, err := portEnv("IB_TEST_PG_PORT")
	if err != nil {
		return nil, err
	}

	redisPort, err := portEnv("IB_TEST_REDIS_PORT")
	if err != nil {
		return nil, err
	}

	password, err := matchingEnv("IB_TEST_PG_PASSWORD", passwordPattern)
	if err != nil {
		return nil, err
	}

	database, err := matchingEnv("IB_HANDOFF_DB", databasePattern)
	if err != nil {
		return nil, err
	}

	dsn := &url.URL{
		Scheme:   "postgres",
		User:     url.UserPassword("postgres", password),
		Host:     net.JoinHostPort(loopback, postgresPort),
		Path:     "/" + database,
		RawQuery: "sslmode=disable",
	}

	return &configs.Config{
		TimezoneShiftSeconds: 0,
		DB:                   configs.SectionDB{ConnectionString: dsn.String()},
		Redis: configs.SectionRedis{
			Host:               loopback,
			Port:               redisPort,
			DB:                 14,
			ClientCacheEnabled: false,
		},
	}, nil
}

func matchingEnv(name string, pattern *regexp.Regexp) (string, error) {
	value := os.Getenv(name)
	if !pattern.MatchString(value) {
		return "", failure{"environment", "invalid " + name}
	}

	return value, nil
}

// portEnv reads a port, refusing the default ports of both services so that a
// developer's own server is never reached.
func portEnv(name string) (string, error) {
	value, err := matchingEnv(name, portPattern)
	if err != nil {
		return "", err
	}

	port, err := strconv.Atoi(value)
	if err != nil || port > 65535 || port == 5432 || port == 6379 {
		return "", failure{"environment", "invalid " + name}
	}

	return value, nil
}

// dropPostgresEnv removes the PG* variables of this process, which lib/pq
// would otherwise merge into the connection.
func dropPostgresEnv() {
	for _, entry := range os.Environ() {
		name, _, _ := strings.Cut(entry, "=")
		if strings.HasPrefix(strings.ToUpper(name), "PG") {
			_ = os.Unsetenv(name)
		}
	}
}

func newMessage(chat *tgbotapi.Chat, from *tgbotapi.User, id, date int, text string) *tgbotapi.Message {
	return &tgbotapi.Message{MessageID: id, From: from, Date: date, Chat: chat, Text: text}
}

func (p *peer) seed() error {
	ctx := context.Background()
	date := int(time.Now().Add(-120 * time.Second).Unix())

	original := newMessage(groupA, ada, 101, date, "A original")
	reply := newMessage(groupA, ada, 102, date, "A reply")
	reply.ReplyToMessage = original
	withdrawn := newMessage(groupA, ada, 103, date, "A withdrawn")

	steps := []struct {
		stage string
		run   func() error
	}{
		{"seed chat A", func() error { return p.seedChat(groupA, "zh-TW") }},
		{"seed chat B", func() error { return p.seedChat(groupB, "en") }},
		{"seed message 101", func() error { return p.histories.SaveOneTelegramChatHistory(original) }},
		{"seed message 101 again", func() error { return p.histories.SaveOneTelegramChatHistory(original) }},
		{"seed message 102", func() error { return p.histories.SaveOneTelegramChatHistory(reply) }},
		{"seed message 103", func() error { return p.histories.SaveOneTelegramChatHistory(withdrawn) }},
		{"tombstone message 103", func() error {
			return p.histories.TombstoneTelegramChatHistories(chatA, []int64{103})
		}},
		{"seed recap log", func() error {
			recap, err := p.db.LogChatHistoriesRecap.
				Create().
				SetChatID(chatA).
				SetRecapInputs("A input").
				SetRecapOutputs("A output").
				SetPromptTokenUsage(1).
				SetCompletionTokenUsage(2).
				SetTotalTokenUsage(3).
				SetFromPlatform(int(chathistories.FromPlatformTelegram)).
				SetRecapType(int(chathistories.RecapTypeForGroup)).
				SetModelName("fixture-a").
				SetLanguage("zh-TW").
				SetFirstMessageID(101).
				SetLastMessageID(102).
				Save(ctx)
			if err != nil {
				return err
			}

			return p.histories.FeedbackRecapsReactToChatIDAndLogID(chatA, recap.ID, ada.ID, feedbackchathistoriesrecapsreactions.TypeUpVote)
		}},
		{"seed variants", func() error {
			_, err := p.histories.SaveRecapLanguageVariants(ctx, chathistories.SaveRecapLanguageVariantsParams{
				Token:           "portA001",
				ChatID:          chatA,
				DefaultLanguage: "zh-TW",
				Variants:        variantsA,
			})

			return err
		}},
		{"enable private session", func() error {
			return p.histories.EnabledRecapForwardedFromPrivateMessages(ada.ID)
		}},
		{"seed private message", func() error {
			return p.histories.SaveOneTelegramPrivateForwardedReplayChatHistory(newMessage(privateA, ada, 301, date, "A batch"))
		}},
		{"seed migration", func() error {
			return p.histories.RecordChatMigration(ctx, -9103, -1000000009103, time.Unix(1700000000, 0))
		}},
	}

	for _, step := range steps {
		if err := step.run(); err != nil {
			return fail(step.stage, err)
		}
	}

	return nil
}

func (p *peer) seedChat(chat *tgbotapi.Chat, language string) error {
	chatType := telegram.ChatType(chat.Type)

	err := p.chats.EnableChatHistoriesRecapForGroups(chat.ID, chatType, chat.Title)
	if err != nil {
		return err
	}

	err = p.chats.SetLanguageForGroups(chat.ID, chatType, chat.Title, language)
	if err != nil {
		return err
	}

	return p.chats.SetAutoRecapRatesPerDay(chat.ID, 4)
}

// schedule relies on the service constructor, which queues the next automatic
// recap of every enabled chat. The bot, i18n and verifier are only used by the
// worker, which is never started.
func (p *peer) schedule() error {
	_, err := autorecap.NewAutoRecapService()(autorecap.NewAutoRecapParams{
		Lifecycle:     p.lifecycle,
		Logger:        p.log,
		ChatHistories: p.histories,
		TgChats:       p.chats,
		Digger:        p.digger,
		Config:        p.config,
	})
	if err != nil {
		return fail("schedule recaps", err)
	}

	return nil
}

// handBack checks what the Rust side left behind, then edits two of its
// messages and reads the edits back.
func (p *peer) handBack() error {
	_, err := p.expectWindow("read chat A", chatA, []row{
		{messageID: 101, text: "A rust"},
		{messageID: 101, text: "A rust"},
		{messageID: 102, text: "A reply", repliedTo: 101, quote: "A rust"},
	})
	if err != nil {
		return err
	}

	groupDate, err := p.expectWindow("read chat B", chatB, []row{
		{messageID: 201, text: "B original"},
		{messageID: 201, text: "B original"},
		{messageID: 202, text: "B reply", repliedTo: 201, quote: "B original"},
	})
	if err != nil {
		return err
	}

	err = p.expectVariants("read variants A", "portA001", chatA, "zh-TW", variantsA)
	if err != nil {
		return err
	}

	err = p.expectVariants("read variants B", "portB001", chatB, "en", variantsB)
	if err != nil {
		return err
	}

	err = p.expectRecaps()
	if err != nil {
		return err
	}

	_, err = p.expectPrivate("read private A", ada.ID, 301, "A rust batch")
	if err != nil {
		return err
	}

	privateDate, err := p.expectPrivate("read private B", bea.ID, 302, "B batch")
	if err != nil {
		return err
	}

	err = p.histories.UpdateOneTelegramChatHistory(newMessage(groupB, bea, 201, groupDate, "B go"))
	if err != nil {
		return fail("edit chat B", err)
	}

	err = p.histories.UpdateOneTelegramChatHistory(newMessage(privateB, bea, 302, privateDate, "B go batch"))
	if err != nil {
		return fail("edit private B", err)
	}

	_, err = p.expectWindow("read edited chat B", chatB, []row{
		{messageID: 201, text: "B go"},
		{messageID: 201, text: "B go"},
		{messageID: 202, text: "B reply", repliedTo: 201, quote: "B go"},
	})
	if err != nil {
		return err
	}

	_, err = p.expectPrivate("read edited private B", bea.ID, 302, "B go batch")

	return err
}

// row is the part of a stored message the handoff compares.
type row struct {
	messageID int64
	text      string
	repliedTo int64
	quote     string
}

// expectWindow requires the recap window of a chat to hold exactly want, which
// must not be empty, and returns the Telegram date of its first message.
func (p *peer) expectWindow(stage string, chatID int64, want []row) (int, error) {
	window, err := p.histories.FindRecapWindow(chatID, 24*time.Hour)
	if err != nil {
		return 0, fail(stage, err)
	}

	got := make([]row, 0, len(window.Histories))
	for _, history := range window.Histories {
		got = append(got, row{
			messageID: history.MessageID,
			text:      history.Text,
			repliedTo: history.RepliedToMessageID,
			quote:     history.RepliedToText,
		})
	}

	if !slices.Equal(got, want) {
		return 0, mismatch(stage)
	}

	return int(window.Histories[0].ChattedAt / 1000), nil
}

func (p *peer) expectVariants(stage, token string, chatID int64, language string, want map[string]string) error {
	set, found, err := p.histories.FindRecapLanguageVariantsByToken(context.Background(), token)
	if err != nil {
		return fail(stage, err)
	}
	if !found || set.ChatID != chatID || set.DefaultLanguage != language || !maps.Equal(set.Variants, want) {
		return mismatch(stage)
	}

	return nil
}

// expectRecaps requires one recap log per chat, each with a single up vote.
func (p *peer) expectRecaps() error {
	const stage = "read recap logs"

	recaps, err := p.db.LogChatHistoriesRecap.Query().All(context.Background())
	if err != nil {
		return fail(stage, err)
	}

	want := map[int64]string{chatA: "A output", chatB: "B output"}
	if len(recaps) != len(want) {
		return mismatch(stage)
	}

	for _, recap := range recaps {
		output, ok := want[recap.ChatID]
		if !ok || recap.RecapOutputs != output {
			return mismatch(stage)
		}

		delete(want, recap.ChatID)

		counts, err := p.histories.FindFeedbackRecapsReactionCountsForChatIDAndLogID(recap.ChatID, recap.ID)
		if err != nil {
			return fail("read reactions", err)
		}
		if counts != (chathistories.FeedbackChatHistoriesRecapsReactionsCounts{UpVotes: 1}) {
			return mismatch("read reactions")
		}
	}

	return nil
}

// expectPrivate requires the forwarded batch of a user to hold exactly one
// message and returns its Telegram date.
func (p *peer) expectPrivate(stage string, userID int64, messageID int, text string) (int, error) {
	batch, err := p.histories.FindPrivateForwardedChatHistories(userID)
	if err != nil {
		return 0, fail(stage, err)
	}
	if len(batch) != 1 || batch[0].ChatID != userID || batch[0].MessageID != messageID || batch[0].Text != text {
		return 0, mismatch(stage)
	}

	return int(batch[0].ChattedAt / 1000), nil
}
