// Local MTProto interoperability fixture. Build in the pinned Go archive.
package main

import (
	"context"
	"crypto/rand"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"time"

	"github.com/gotd/td/bin"
	"github.com/gotd/td/crypto"
	"github.com/gotd/td/mt"
	"github.com/gotd/td/proto"
	"github.com/gotd/td/tg"
	"github.com/gotd/td/transport"
)

// Never report a decoder error, request body or session value to the runner.
func require(ok bool) {
	if !ok {
		fmt.Println("REJECT")
		os.Exit(1)
	}
}

func main() {
	defer func() { require(recover() == nil) }()
	ctx, cancel := context.WithTimeout(context.Background(), 170*time.Second)
	defer cancel()
	tcp, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1)})
	require(err == nil)
	deadline, _ := ctx.Deadline()
	require(tcp.SetDeadline(deadline) == nil)
	listener := transport.ListenCodec(transport.Full.Codec, tcp)
	defer listener.Close()
	fmt.Println("PORT", tcp.Addr().(*net.TCPAddr).Port)

	var key crypto.Key
	for i := range key {
		key[i] = 0x42
	}
	for _, steps := range [][]string{
		{"INIT", "SELF", "LOGIN", "SELF", "CHANNELS", "CHANNEL_MESSAGES", "BASIC_MESSAGES", "PING", "BASIC_MESSAGES"},
		{"INIT", "SELF", "SELF", "BASIC_MESSAGES",
			"PRIVATE", "INVALID", "MESSAGE_ERROR", "RECOVERED", "REVOKED"},
	} {
		conn, err := listener.Accept()
		require(err == nil)
		fmt.Println("CONNECT")
		p := peer{
			conn: conn, steps: steps, key: key.WithID(),
			cipher: crypto.NewServerCipher(rand.Reader), ids: proto.NewMessageIDGen(time.Now),
		}
		p.serve(ctx)
		conn.Close()
	}
}

type peer struct {
	conn   transport.Conn
	steps  []string
	key    crypto.AuthKey
	cipher crypto.Cipher
	ids    *proto.MessageIDGen
	seq    int32
}

func (p *peer) serve(ctx context.Context) {
	for {
		var frame bin.Buffer
		readCtx, cancel := context.WithTimeout(ctx, 90*time.Second)
		err := p.conn.Recv(readCtx, &frame)
		cancel()
		if errors.Is(err, io.EOF) {
			require(len(p.steps) == 0)
			return
		}
		require(err == nil)
		envelope, err := p.cipher.DecryptFromBuffer(p.key, &frame)
		require(err == nil)
		body := bin.Buffer{Buf: envelope.Data()}
		id, err := body.PeekID()
		require(err == nil)
		if id == proto.MessageContainerTypeID {
			var container proto.MessageContainer
			require(container.Decode(&body) == nil && body.Len() == 0 && len(container.Messages) > 0)
			fmt.Println("CONTAINER")
			for _, message := range container.Messages {
				p.handle(ctx, envelope, message.ID, &bin.Buffer{Buf: message.Body})
			}
		} else {
			p.handle(ctx, envelope, envelope.MessageID, &body)
		}
	}
}

func (p *peer) handle(ctx context.Context, envelope *crypto.EncryptedMessageData, msgID int64, body *bin.Buffer) {
	id, err := body.PeekID()
	require(err == nil)
	var reply bin.Encoder
	seq := p.seq
	switch id {
	case mt.MsgsAckTypeID:
		var ack mt.MsgsAck
		require(ack.Decode(body) == nil && body.Len() == 0)
		fmt.Println("ACK")
		return
	case mt.PingDelayDisconnectRequestTypeID:
		var ping mt.PingDelayDisconnectRequest
		require(ping.Decode(body) == nil && body.Len() == 0)
		if len(p.steps) > 0 && p.steps[0] == "PING" {
			p.steps = p.steps[1:]
		}
		fmt.Println("PING")
		reply = &mt.Pong{MsgID: msgID, PingID: ping.PingID}
	case mt.GetFutureSaltsRequestTypeID:
		var salts mt.GetFutureSaltsRequest
		require(salts.Decode(body) == nil && body.Len() == 0)
		fmt.Println("SALTS")
		now := int(time.Now().Unix())
		reply = &mt.FutureSalts{
			ReqMsgID: msgID, Now: now,
			Salts: []mt.FutureSalt{{ValidSince: now - 1, ValidUntil: now + 3600, Salt: 10}},
		}
	case tg.InvokeWithoutUpdatesRequestTypeID:
		reply = &proto.Result{RequestMessageID: msgID, Result: p.rpc(body)}
		seq++
		p.seq += 2
	default:
		require(false)
	}

	var data, packet bin.Buffer
	require(reply.Encode(&data) == nil)
	response := crypto.EncryptedMessageData{
		Salt: envelope.Salt, SessionID: envelope.SessionID,
		MessageID: p.ids.New(proto.MessageServerResponse), SeqNo: seq,
		MessageDataLen: int32(data.Len()), MessageDataWithPadding: data.Raw(),
	}
	require(p.cipher.Encrypt(p.key, response, &packet) == nil)
	require(p.conn.Send(ctx, &packet) == nil)
}

func (p *peer) rpc(body *bin.Buffer) []byte {
	require(len(p.steps) > 0)
	event := p.steps[0]
	p.steps = p.steps[1:]
	// Decode the entire expected nesting, including the outer constructor.
	decode := func(query bin.Object) {
		request := tg.InvokeWithoutUpdatesRequest{Query: query}
		require(request.Decode(body) == nil && body.Len() == 0)
	}
	var result bin.Buffer
	switch event {
	case "INIT":
		layer := tg.InvokeWithLayerRequest{Query: &tg.InitConnectionRequest{Query: &tg.HelpGetConfigRequest{}}}
		decode(&layer)
		require(layer.Layer == 233)
		require(result.Encode(&tg.Config{ThisDC: 2}) == nil)
	case "SELF":
		var users tg.UsersGetUsersRequest
		decode(&users)
		require(len(users.ID) == 1)
		_, self := users.ID[0].(*tg.InputUserSelf)
		require(self)
		if len(p.steps) > 0 && p.steps[0] == "LOGIN" {
			require(result.Encode(&mt.RPCError{ErrorCode: 401, ErrorMessage: "AUTH_KEY_UNREGISTERED"}) == nil)
		} else {
			result.PutVectorHeader(1)
			putSelf(&result)
		}
	case "LOGIN":
		decode(&tg.AuthImportBotAuthorizationRequest{})
		result.PutID(tg.AuthAuthorizationTypeID)
		result.PutInt(0)
		putSelf(&result)
	case "CHANNELS":
		decode(&tg.ChannelsGetChannelsRequest{})
		require(result.Encode(&tg.MessagesChats{}) == nil)
	case "CHANNEL_MESSAGES":
		decode(&tg.ChannelsGetMessagesRequest{})
		require(result.Encode(&tg.MessagesMessagesNotModified{Count: 0}) == nil)
	case "BASIC_MESSAGES":
		decode(&tg.MessagesGetMessagesRequest{})
		require(result.Encode(&tg.MessagesMessagesNotModified{Count: 0}) == nil)
	case "PRIVATE":
		decode(&tg.ChannelsGetChannelsRequest{})
		require(result.Encode(&mt.RPCError{ErrorCode: 406, ErrorMessage: "CHANNEL_PRIVATE"}) == nil)
	case "INVALID":
		decode(&tg.ChannelsGetChannelsRequest{})
		require(result.Encode(&mt.RPCError{ErrorCode: 400, ErrorMessage: "CHANNEL_INVALID"}) == nil)
	case "MESSAGE_ERROR":
		decode(&tg.ChannelsGetMessagesRequest{})
		require(result.Encode(&mt.RPCError{ErrorCode: 500, ErrorMessage: "INTERNAL"}) == nil)
	case "RECOVERED":
		decode(&tg.ChannelsGetMessagesRequest{})
		require(result.Encode(&tg.MessagesMessagesNotModified{Count: 0}) == nil)
	case "REVOKED":
		decode(&tg.ChannelsGetChannelsRequest{})
		require(result.Encode(&mt.RPCError{ErrorCode: 401, ErrorMessage: "SESSION_REVOKED"}) == nil)
	default:
		require(false)
	}
	fmt.Println(event)
	return result.Raw()
}

// The client uses layer 233, whose user constructor differs from gotd v0.115.0.
func putSelf(b *bin.Buffer) {
	b.PutID(0xb1b8cc83)
	b.PutInt(1<<10 | 1<<14) // self, bot
	b.PutInt(0)             // flags2
	b.PutLong(42)
	b.PutInt(1) // bot_info_version
}
